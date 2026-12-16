//! High-level cast orchestration: discovery, capture/audio preparation, P2P
//! activation, WFD RTSP session, media pipeline supervision and cleanup.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::audio::AudioRouting;
use crate::caps_cache;
use crate::media::{self, MediaPipeline, PipelineConfig, PipelineSource, UdpTarget};
use crate::nm::{self, Peer, P2pDevice};
use crate::picker::{self, PickOutcome, PickerRequest};
use crate::portal::PortalSession;
use crate::rtsp_server::{self, WfdEvent};
use crate::wfd::params::{Mode, SelectedFormats, SinkParams};
use crate::iface;

#[derive(Debug, Clone)]
pub struct CastOptions {
    pub sink: Option<String>,
    /// None = ask the user in the popup (falls back to picker::FALLBACK_MODE
    /// when no GUI picker is available).
    pub mode: Option<Mode>,
    pub bitrate_kbps: Option<u32>,
    pub audio: bool,
    pub av_offset_ms: i32,
    pub discover_timeout: u64,
    pub test_pattern: bool,
}

impl Default for CastOptions {
    fn default() -> Self {
        CastOptions {
            sink: None,
            mode: None,
            bitrate_kbps: None,
            audio: true,
            av_offset_ms: 0,
            discover_timeout: 30,
            test_pattern: false,
        }
    }
}

type ShutdownFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

fn shutdown_future() -> ShutdownFuture {
    Box::pin(async {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        match &mut sigterm {
            Some(stream) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = stream.recv() => {}
                }
            }
            None => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    })
}

enum CancelOr<T> {
    Done(T),
    Cancelled,
}

async fn with_shutdown<F: std::future::Future>(fut: F, shutdown: &mut ShutdownFuture) -> CancelOr<F::Output> {
    tokio::select! {
        biased;
        _ = shutdown.as_mut() => CancelOr::Cancelled,
        out = fut => CancelOr::Done(out),
    }
}

#[derive(Default)]
struct Cleanup {
    nm_conn: Option<zbus::Connection>,
    nm_state: Option<nm::P2pConnection>,
    audio: Option<AudioRouting>,
    portal: Option<PortalSession>,
    pipeline: Option<MediaPipeline>,
}

impl Cleanup {
    async fn run(&mut self) {
        if let Some(mut pipeline) = self.pipeline.take() {
            pipeline.stop();
            info!("media pipeline stopped");
        }
        if let Some(mut portal) = self.portal.take() {
            portal.close().await;
            debug!("portal session closed");
        }
        if let Some(mut audio) = self.audio.take() {
            audio.stop().await;
        }
        if let (Some(conn), Some(state)) = (self.nm_conn.clone(), self.nm_state.take()) {
            nm::teardown(&conn, &state).await;
            info!("Wi-Fi Direct connection cleaned up");
        }
    }
}

/// Run a cast session until stopped by the user, by the sink, or by an error.
/// Resources are always cleaned up before returning.
pub async fn run_cast(opts: CastOptions) -> Result<()> {
    let mut cleanup = Cleanup::default();
    let mut shutdown = shutdown_future();
    let result = run_cast_inner(&opts, &mut cleanup, &mut shutdown).await;
    if cleanup.pipeline.is_some() || cleanup.portal.is_some() || cleanup.nm_state.is_some() {
        info!("cleaning up...");
    }
    cleanup.run().await;
    result
}

async fn run_cast_inner(
    opts: &CastOptions,
    cleanup: &mut Cleanup,
    shutdown: &mut ShutdownFuture,
) -> Result<()> {
    // ---- preflight (no state changed yet) ----
    let missing = media::missing_elements(opts.test_pattern, opts.audio)
        .map_err(|e| anyhow!("{e}"))?;
    if !missing.is_empty() {
        bail!(
            "missing required GStreamer elements: {}",
            missing.join(", ")
        );
    }
    if !opts.test_pattern && opts.audio {
        AudioRouting::check()
            .await
            .context("audio preflight failed (pactl / PipeWire pulse server not available)")?;
    }
    let listener = rtsp_server::bind_control_listener(rtsp_server::DEFAULT_CONTROL_PORT)
        .await
        .context("could not listen on TCP port 7236 (is another casting app, e.g. GNOME Network Displays, still running?)")?;

    let nm_conn = nm::system_connection()
        .await
        .map_err(|e| anyhow!("cannot connect to NetworkManager system bus: {e}"))?;
    cleanup.nm_conn = Some(nm_conn.clone());
    let p2p_device = nm::find_p2p_device(&nm_conn)
        .await
        .map_err(|e| anyhow!("{e}"))?;

    // ---- discovery ----
    nm::start_find(&nm_conn, &p2p_device)
        .await
        .map_err(|e| anyhow!("could not start Wi-Fi Direct discovery: {e}"))?;
    info!(
        "searching for a Fire TV / Miracast sink in Display Mirroring mode (up to {}s)...",
        opts.discover_timeout
    );
    let Some(selection) = discover_peers(&nm_conn, &p2p_device, opts, shutdown).await? else {
        info!("cancelled during discovery");
        return Ok(());
    };

    // ---- TV picker (only when several Wi-Fi Display sinks are discovered) ----
    let (mut candidates, select_sink) = match selection {
        PeerSelection::Single(peer) => (vec![peer], false),
        PeerSelection::Multiple(peers) => (peers, true),
    };
    let mut peer = if select_sink {
        let req = PickerRequest {
            peers: &candidates,
            select_sink: true,
            modes: None,
            recommended: None,
            target_name: None,
            screen_size: None,
        };
        let outcome = match with_shutdown(picker::pick(&req), shutdown).await {
            CancelOr::Cancelled => {
                info!("cancelled while choosing a sink");
                return Ok(());
            }
            CancelOr::Done(o) => o,
        };
        match outcome {
            PickOutcome::Selected { sink_index, .. } => {
                let idx = sink_index.ok_or_else(|| anyhow!("picker did not return a sink"))?;
                candidates.swap_remove(idx.min(candidates.len().saturating_sub(1)))
            }
            PickOutcome::Cancelled => {
                info!("selection cancelled");
                return Ok(());
            }
            PickOutcome::Unavailable(reason) => {
                let list = candidates
                    .iter()
                    .map(|p| format!("{} ({})", display_peer_name(p), p.hw_address))
                    .collect::<Vec<_>>()
                    .join("; ");
                bail!(
                    "multiple WFD sinks found and the selection window is unavailable ({reason}); \
                     re-run with --sink <name or MAC>: {list}"
                );
            }
        }
    } else {
        candidates.remove(0)
    };
    info!(
        "selected sink: {} ({}) [{}]",
        display_peer_name(&peer),
        peer.hw_address,
        peer.role_label()
    );

    // ---- capture preparation (portal dialog) ----
    if !opts.test_pattern {
        info!("requesting screen capture permission (approve the GNOME screen share dialog)...");
        let portal = match with_shutdown(PortalSession::start(), shutdown).await {
            CancelOr::Cancelled => {
                info!("cancelled while waiting for screen capture permission");
                return Ok(());
            }
            CancelOr::Done(res) => res.map_err(|e| anyhow!("screen capture portal failed: {e}"))?,
        };
        cleanup.portal = Some(portal);
    }

    // Actual pixel resolution of the monitor selected for capture (from the
    // portal stream properties); used to mark the recommended resolution.
    let screen_size: Option<(u32, u32)> = cleanup
        .portal
        .as_ref()
        .and_then(|p| p.stream_size());
    if let Some((w, h)) = screen_size {
        info!("PC screen resolution for capture: {w}x{h}");
    }

    // ---- resolution selection from cached TV capabilities (if known) ----
    // If this TV's M3 capabilities were seen before, show the TV-supported
    // resolution popup now so the live handshake stays fast. Otherwise the
    // popup is shown when the live M3 response arrives below.
    let mut requested_mode = opts.mode;
    if requested_mode.is_none() {
        if let Some(cached_params) = caps_cache::load(&peer.hw_address) {
            let supported = cached_params.supported_modes();
            if !supported.is_empty() {
                match pick_mode_popup(&supported, &peer, screen_size, shutdown).await? {
                    Some(mode) => {
                        info!(mode = %mode, "selected stream mode from cached TV capabilities");
                        requested_mode = Some(mode);
                    }
                    None => {
                        info!("resolution selection cancelled");
                        return Ok(());
                    }
                }
            }
        } else {
            debug!(
                hw = %peer.hw_address,
                "no cached TV capabilities yet; resolution will be chosen after M3"
            );
        }
    }

    // Waiting on the portal dialog / resolution popup can exceed NetworkManager's
    // discovery lifetime and remove the peer object from D-Bus. Re-resolve the
    // peer by MAC (rescanning if necessary) before connecting.
    peer = match refresh_peer(&nm_conn, &p2p_device, &peer, shutdown).await? {
        Some(updated) => updated,
        None => {
            info!("cancelled while refreshing TV discovery");
            return Ok(());
        }
    };

    // ---- audio routing (after the dialog so local audio is not silent while waiting) ----
    if opts.audio && !opts.test_pattern {
        let routing = AudioRouting::start()
            .await
            .context("failed to set up cast audio sink")?;
        cleanup.audio = Some(routing);
    }

    // ---- activate Wi-Fi Direct ----
    let state = match with_shutdown(nm::connect_p2p(&nm_conn, &p2p_device, &peer), shutdown).await {
        CancelOr::Cancelled => {
            info!("cancelled while connecting");
            return Ok(());
        }
        CancelOr::Done(res) => res.map_err(|e| anyhow!("Wi-Fi Direct connection failed: {e}"))?,
    };
    cleanup.nm_state = Some(state);
    let p2p_ip = match with_shutdown(nm::wait_for_p2p_ipv4(Duration::from_secs(15)), shutdown).await {
        CancelOr::Cancelled => {
            info!("cancelled while waiting for the Wi-Fi Direct link");
            return Ok(());
        }
        CancelOr::Done(v) => v,
    };
    if let Some((iface_name, ip)) = p2p_ip {
        info!("Wi-Fi Direct link up: {iface_name} {ip}");
    } else {
        warn!("Wi-Fi Direct group interface with IPv4 not observed yet (continuing)");
    }

    // ---- wait for the sink's RTSP connection ----
    info!("waiting for Fire TV to connect to RTSP port 7236...");
    let Some(stream) = accept_sink(&listener, opts.test_pattern, shutdown).await? else {
        info!("cancelled while waiting for the Fire TV");
        return Ok(());
    };
    let (peer_addr, local_addr) = (
        stream.peer_addr().ok(),
        stream.local_addr().ok(),
    );
    info!(peer = ?peer_addr, local = ?local_addr, "Fire TV opened the RTSP control channel");

    // ---- drive the WFD RTSP session + media pipeline ----
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<WfdEvent>();
    let (selection_tx, selection_rx) =
        tokio::sync::oneshot::channel::<Result<SelectedFormats, ()>>();
    let mut selection_tx = Some(selection_tx);
    let rtsp_handle = tokio::spawn(rtsp_server::serve_wfd_session(stream, ev_tx, selection_rx));

    let mut outcome: Result<()> = Ok(());
    let mut last_status = Instant::now();
    let mut last_activity = Instant::now();
    let mut last_packets = 0u64;
    let mut last_bytes = 0u64;
    let mut last_video = 0u64;
    let mut last_audio = 0u64;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.as_mut() => {
                info!("stopping cast (interrupted)");
                break;
            }
            ev = ev_rx.recv() => {
                match ev {
                    Some(WfdEvent::Capabilities(params)) => {
                        // Remember this TV's real M3 capabilities for next runs.
                        caps_cache::save(&peer.hw_address, &params);
                        match choose_from_capabilities(
                            requested_mode,
                            opts.audio,
                            &params,
                            &peer,
                            screen_size,
                            shutdown,
                        )
                        .await
                        {
                            Ok(Some(selected)) => {
                                info!(
                                    mode = %selected.mode,
                                    "selected stream mode supported by the TV"
                                );
                                match selection_tx.take() {
                                    Some(tx) => {
                                        if tx.send(Ok(selected)).is_err() {
                                            outcome = Err(anyhow!(
                                                "RTSP session ended before the mode selection could be applied"
                                            ));
                                            break;
                                        }
                                    }
                                    None => {
                                        outcome = Err(anyhow!("internal error: duplicate capability offer"));
                                        break;
                                    }
                                }
                            }
                            Ok(None) => {
                                info!("resolution selection cancelled");
                                outcome = Ok(());
                                break;
                            }
                            Err(e) => {
                                outcome = Err(e);
                                break;
                            }
                        }
                    }
                    Some(WfdEvent::Play(play)) => {
                        if cleanup.pipeline.is_some() {
                            warn!("ignoring duplicate PLAY from sink");
                            continue;
                        }
                        let mode = play.selected.mode;
                        let bitrate = opts
                            .bitrate_kbps
                            .unwrap_or_else(|| mode.default_bitrate_kbps());
                        let built = build_and_start_media(opts, cleanup, &play, mode, bitrate);
                        match built {
                            Ok(pipeline) => {
                                cleanup.pipeline = Some(pipeline);
                                let now = Instant::now();
                                last_status = now;
                                last_activity = now;
                                last_packets = 0;
                                last_bytes = 0;
                                last_video = 0;
                                last_audio = 0;
                                info!(
                                    sink = %play.sink_ip,
                                    rtp_port = play.rtp_port,
                                    mode = %mode,
                                    bitrate_kbps = bitrate,
                                    audio = opts.audio,
                                    "streaming started"
                                );
                            }
                            Err(e) => {
                                outcome = Err(e);
                                break;
                            }
                        }
                    }
                    Some(WfdEvent::IdrRequest) => {
                        if let Some(pipeline) = cleanup.pipeline.as_ref() {
                            let ok = pipeline.force_keyframe();
                            debug!(ok, "sink requested an IDR frame");
                        } else {
                            debug!("IDR request before PLAY ignored");
                        }
                    }
                    Some(WfdEvent::Ended { error }) => {
                        match error {
                            Some(e) => outcome = Err(anyhow!("cast ended: {e}")),
                            None => info!("cast ended by the Fire TV"),
                        }
                        break;
                    }
                    None => {
                        outcome = Err(anyhow!("RTSP session ended unexpectedly"));
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                if let Some(pipeline) = cleanup.pipeline.as_ref() {
                    if let Some(err) = pipeline.poll_message() {
                        outcome = Err(anyhow!("{err}"));
                        break;
                    }
                    let now = Instant::now();
                    let stats = pipeline.stats();
                    if stats.rtp_packets != last_packets {
                        last_packets = stats.rtp_packets;
                        last_activity = now;
                    }
                    if now.duration_since(last_status) >= Duration::from_secs(2) {
                        let dt = now.duration_since(last_status).as_secs_f64().max(0.001);
                        let fps = stats.video_frames.saturating_sub(last_video) as f64 / dt;
                        let afps = stats.audio_frames.saturating_sub(last_audio) as f64 / dt;
                        let mbps = stats.rtp_bytes.saturating_sub(last_bytes) as f64 * 8.0 / dt / 1_000_000.0;
                        info!(
                            "streaming: {:.1} video fps, {:.1} audio fps, {:.2} Mbit/s RTP, {:.0}s elapsed",
                            fps,
                            afps,
                            mbps,
                            stats.elapsed.as_secs_f64()
                        );
                        last_status = now;
                        last_video = stats.video_frames;
                        last_audio = stats.audio_frames;
                        last_bytes = stats.rtp_bytes;
                    }
                    if now.duration_since(last_activity) >= Duration::from_secs(15) {
                        outcome = Err(anyhow!(
                            "no RTP packets have been sent for 15s; media pipeline appears stalled"
                        ));
                        break;
                    }
                }
            }
        }
    }

    rtsp_handle.abort();
    outcome
}

/// Show the resolution popup offering only the TV-supported modes, in
/// picker order, with the mode matching the current PC screen resolution at
/// the top marked "(recommended)". Returns the chosen mode, or `Ok(None)` if
/// cancelled. When no GUI picker is available, falls back to the recommended
/// (best TV-supported) mode.
async fn pick_mode_popup(
    supported: &[Mode],
    peer: &Peer,
    screen_size: Option<(u32, u32)>,
    shutdown: &mut ShutdownFuture,
) -> Result<Option<Mode>> {
    let recommended = picker::recommended_for(supported, screen_size);
    let ordered = picker::modes_for_tv(supported, recommended);
    if ordered.is_empty() {
        bail!("the Fire TV advertised no supported progressive H.264 baseline video modes");
    }
    info!(
        supported = supported.len(),
        recommended = ?recommended,
        screen = ?screen_size,
        "showing TV-supported resolution picker"
    );
    let target_name = display_peer_name(peer).to_string();
    let req = PickerRequest {
        peers: std::slice::from_ref(peer),
        select_sink: false,
        modes: Some(&ordered),
        recommended,
        target_name: Some(&target_name),
        screen_size,
    };
    let outcome = match with_shutdown(picker::pick(&req), shutdown).await {
        CancelOr::Cancelled => {
            info!("cancelled while choosing a resolution");
            return Ok(None);
        }
        CancelOr::Done(o) => o,
    };
    match outcome {
        PickOutcome::Selected { mode: Some(mode), .. } => Ok(Some(mode)),
        PickOutcome::Selected { mode: None, .. } => {
            Err(anyhow!("resolution picker did not return a mode"))
        }
        PickOutcome::Cancelled => {
            info!("resolution selection cancelled");
            Ok(None)
        }
        PickOutcome::Unavailable(reason) => {
            let mode = recommended
                .or_else(|| picker::default_for(&ordered))
                .ok_or_else(|| anyhow!("no supported video mode is available"))?;
            warn!(
                "resolution picker unavailable ({reason}); using TV-supported default mode {mode}"
            );
            Ok(Some(mode))
        }
    }
}

/// Decide the stream mode once the Fire TV has reported its actual M3
/// capabilities. With `--mode` (or a mode chosen from cached capabilities)
/// the requested mode must be supported by the TV; otherwise a popup offers
/// only the TV-supported modes with the current screen-matched recommendation
/// first. Returns `Ok(None)` if the user cancelled the resolution popup.
async fn choose_from_capabilities(
    requested_mode: Option<Mode>,
    audio: bool,
    params: &SinkParams,
    peer: &Peer,
    screen_size: Option<(u32, u32)>,
    shutdown: &mut ShutdownFuture,
) -> Result<Option<SelectedFormats>> {
    let supported = params.supported_modes();
    if supported.is_empty() {
        bail!("the Fire TV advertised no supported progressive H.264 baseline video modes");
    }
    info!(
        supported_modes = supported.len(),
        "TV capability list received from M3"
    );
    if let Some(requested) = requested_mode {
        let selected = params
            .select(requested, audio)
            .map_err(|e| anyhow!("{e}"))?;
        return Ok(Some(selected));
    }
    let Some(mode) = pick_mode_popup(&supported, peer, screen_size, shutdown).await? else {
        return Ok(None);
    };
    let selected = params
        .select(mode, audio)
        .map_err(|e| anyhow!("{e}"))?;
    Ok(Some(selected))
}

fn build_and_start_media(
    opts: &CastOptions,
    cleanup: &Cleanup,
    play: &rtsp_server::PlayInfo,
    mode: Mode,
    bitrate: u32,
) -> Result<MediaPipeline> {
    if play.rtp_port == 0 {
        bail!("sink reported an invalid RTP port (0)");
    }
    let source = if opts.test_pattern {
        PipelineSource::TestPattern { with_audio: opts.audio }
    } else {
        let portal = cleanup
            .portal
            .as_ref()
            .ok_or_else(|| anyhow!("internal error: portal session missing at PLAY"))?;
        let fd = portal
            .dup_fd_for_pipeline()
            .map_err(|e| anyhow!("could not duplicate portal PipeWire fd: {e}"))?;
        let audio_monitor = if opts.audio {
            cleanup.audio.as_ref().map(|a| a.monitor_device())
        } else {
            None
        };
        if opts.audio && audio_monitor.is_none() {
            bail!("internal error: audio is enabled but audio routing was not prepared");
        }
        PipelineSource::Portal {
            node_id: portal.node_id(),
            fd,
            audio_monitor,
        }
    };
    let cfg = PipelineConfig {
        mode,
        bitrate_kbps: bitrate,
        audio_bitrate_bps: 128_000,
        source,
        target: UdpTarget {
            host: play.sink_ip,
            port: play.rtp_port,
        },
        av_offset_ms: opts.av_offset_ms,
    };
    let mut pipeline =
        MediaPipeline::build(&cfg).map_err(|e| anyhow!("failed to build media pipeline: {e}"))?;
    pipeline
        .start()
        .map_err(|e| anyhow!("failed to start media pipeline: {e}"))?;
    Ok(pipeline)
}

fn display_peer_name(peer: &Peer) -> &str {
    if peer.name.trim().is_empty() {
        "(unnamed WFD peer)"
    } else {
        peer.name.as_str()
    }
}

fn peer_matches(peer: &Peer, target: &str) -> bool {
    let needle = target.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    peer.name.to_lowercase().contains(&needle)
        || peer.hw_address.to_lowercase().contains(&needle)
}

enum PeerSelection {
    Single(Peer),
    Multiple(Vec<Peer>),
}

/// Ensure the selected TV still has a live NetworkManager peer object and
/// return its current object path (matched by Wi-Fi Direct MAC). If the old
/// peer aged out while waiting for the portal dialog/popup, restart discovery
/// and wait for the TV to reappear.
async fn refresh_peer(
    conn: &zbus::Connection,
    device: &P2pDevice,
    peer: &Peer,
    shutdown: &mut ShutdownFuture,
) -> Result<Option<Peer>> {
    if let Ok(peers) = nm::list_wfd_peers(conn, device).await {
        if let Some(found) = peers
            .into_iter()
            .find(|p| p.hw_address.eq_ignore_ascii_case(&peer.hw_address))
        {
            return Ok(Some(found));
        }
    }
    info!(
        hw = %peer.hw_address,
        "TV peer aged out of Wi-Fi Direct discovery; rescanning..."
    );
    if let Err(e) = nm::start_find(conn, device).await {
        debug!("restart discovery failed: {e}");
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match with_shutdown(tokio::time::sleep(Duration::from_millis(250)), shutdown).await {
            CancelOr::Cancelled => return Ok(None),
            CancelOr::Done(()) => {}
        }
        if let Ok(peers) = nm::list_wfd_peers(conn, device).await {
            if let Some(found) = peers
                .into_iter()
                .find(|p| p.hw_address.eq_ignore_ascii_case(&peer.hw_address))
            {
                info!(
                    name = %display_peer_name(&found),
                    hw = %found.hw_address,
                    "TV reappeared in Wi-Fi Direct discovery"
                );
                return Ok(Some(found));
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "the Fire TV ({}) is no longer visible in Wi-Fi Direct discovery; \
                 make sure it is still on the Display Mirroring screen and try again.",
                peer.hw_address
            );
        }
    }
}

fn sorted_sink_candidates(seen: &BTreeMap<String, Peer>) -> Vec<Peer> {
    let mut sinks: Vec<Peer> = seen.values().filter(|p| p.looks_like_sink()).cloned().collect();
    if sinks.is_empty() {
        sinks = seen.values().cloned().collect();
    }
    sinks.sort_by(|a, b| {
        display_peer_name(a)
            .to_lowercase()
            .cmp(&display_peer_name(b).to_lowercase())
            .then_with(|| a.hw_address.cmp(&b.hw_address))
    });
    sinks
}

async fn discover_peers(
    conn: &zbus::Connection,
    device: &P2pDevice,
    opts: &CastOptions,
    shutdown: &mut ShutdownFuture,
) -> Result<Option<PeerSelection>> {
    let deadline = Instant::now() + Duration::from_secs(opts.discover_timeout);
    let mut seen: BTreeMap<String, Peer> = BTreeMap::new();
    let mut first_seen: Option<Instant> = None;
    let mut last_logged: Option<Instant> = None;

    loop {
        match with_shutdown(tokio::time::sleep(Duration::from_millis(250)), shutdown).await {
            CancelOr::Cancelled => return Ok(None),
            CancelOr::Done(()) => {}
        }
        match nm::list_wfd_peers(conn, device).await {
            Ok(peers) => {
                for peer in peers {
                    let key = peer.path.as_str().to_string();
                    if !seen.contains_key(&key) {
                        info!(
                            "found WFD peer: {} ({}) [{}]",
                            display_peer_name(&peer),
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
            Err(e) => debug!("peer poll failed: {e}"),
        }

        if let Some(target) = opts.sink.as_deref() {
            let matches: Vec<&Peer> = seen.values().filter(|p| peer_matches(p, target)).collect();
            match matches.len() {
                1 => return Ok(Some(PeerSelection::Single(matches[0].clone()))),
                n if n > 1 => {
                    let names = matches
                        .iter()
                        .map(|p| format!("{} ({})", display_peer_name(p), p.hw_address))
                        .collect::<Vec<_>>()
                        .join(", ");
                    bail!("--sink '{target}' is ambiguous; matches: {names}");
                }
                _ => {}
            }
        } else if let Some(t0) = first_seen {
            // Brief grace period after the first peer so we detect other TVs
            // that are also in mirroring mode before deciding.
            if t0.elapsed() >= Duration::from_millis(2500) {
                let mut candidates = sorted_sink_candidates(&seen);
                return Ok(Some(match candidates.len() {
                    1 => PeerSelection::Single(candidates.remove(0)),
                    _ => PeerSelection::Multiple(candidates),
                }));
            }
        }

        if Instant::now() >= deadline {
            if seen.is_empty() {
                bail!(
                    "no Wi-Fi Display sink found within {}s. Put the Fire TV in Display Mirroring mode \
                     (Settings > Display & Sounds > Enable Display Mirroring), keep that screen open, and try again.",
                    opts.discover_timeout
                );
            }
            let list = seen
                .values()
                .map(|p| format!("{} ({})", display_peer_name(p), p.hw_address))
                .collect::<Vec<_>>()
                .join("; ");
            match opts.sink.as_deref() {
                Some(target) => bail!("no sink matched --sink '{target}'. Seen: {list}"),
                None => {
                    let mut candidates = sorted_sink_candidates(&seen);
                    return Ok(Some(match candidates.len() {
                        1 => PeerSelection::Single(candidates.remove(0)),
                        _ => PeerSelection::Multiple(candidates),
                    }));
                }
            }
        }

        // Keep a low-rate periodic hint while waiting for the TV.
        if seen.is_empty() && last_logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(8)) {
            last_logged = Some(Instant::now());
            debug!("still searching for Wi-Fi Direct peers...");
        }
    }
}

async fn accept_sink(
    listener: &TcpListener,
    test_pattern: bool,
    shutdown: &mut ShutdownFuture,
) -> Result<Option<TcpStream>> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!(
                "the Fire TV did not connect to RTSP port 7236 within 60s. \
                 Make sure the TV is still on the Display Mirroring screen; if a firewall (e.g. ufw) is enabled, \
                 allow TCP 7236 on the Wi-Fi Direct (p2p-*) interface."
            );
        }
        match with_shutdown(tokio::time::timeout(remaining, listener.accept()), shutdown).await {
            CancelOr::Cancelled => return Ok(None),
            CancelOr::Done(Err(_)) => {
                bail!(
                    "the Fire TV did not connect to RTSP port 7236 within 60s. \
                     Make sure the TV is still on the Display Mirroring screen; if a firewall (e.g. ufw) is enabled, \
                     allow TCP 7236 on the Wi-Fi Direct (p2p-*) interface."
                );
            }
            CancelOr::Done(Ok(Err(e))) => return Err(anyhow!("RTSP accept failed: {e}")),
            CancelOr::Done(Ok(Ok((stream, peer_addr)))) => {
                let local = stream.local_addr().ok();
                if !test_pattern {
                    if let Some(addr) = local {
                        if let IpAddr::V4(local_ip) = addr.ip() {
                            let p2p_ips = iface::p2p_ipv4_interfaces();
                            if !p2p_ips.is_empty() && !p2p_ips.iter().any(|(_, ip)| *ip == local_ip) {
                                warn!(
                                    remote = %peer_addr,
                                    local = %local_ip,
                                    "rejecting RTSP connection that did not arrive on a Wi-Fi Direct interface"
                                );
                                drop(stream);
                                continue;
                            }
                        }
                    }
                }
                return Ok(Some(stream));
            }
        }
    }
}
