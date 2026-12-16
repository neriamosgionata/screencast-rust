//! Offline pipeline self-tests:
//! * `selftest`: synthetic H.264/AAC → MPEG-TS → RTP over localhost UDP
//! * `capture-selftest`: real portal screen capture → same local validation
//!
//! Neither test needs a TV or P2P network. `capture-selftest` opens the GNOME
//! screen-share dialog, then streams to localhost for a few seconds.

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use tokio::net::UdpSocket;
use tracing::{info, warn};

use crate::audio;
use crate::media::{MediaPipeline, PipelineConfig, PipelineSource, UdpTarget};
use crate::portal::PortalSession;
use crate::wfd::params::Mode;

struct RtpInfo {
    pt: u8,
    seq: u16,
    payload: Vec<u8>,
}

fn parse_rtp(pkt: &[u8]) -> Option<RtpInfo> {
    if pkt.len() < 12 || (pkt[0] >> 6) != 2 {
        return None;
    }
    let csrc = (pkt[0] & 0x0f) as usize;
    let ext = (pkt[0] & 0x10) != 0;
    let pt = pkt[1] & 0x7f;
    let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
    let mut header = 12 + csrc * 4;
    if ext {
        if pkt.len() < header + 4 {
            return None;
        }
        let words = u16::from_be_bytes([pkt[header + 2], pkt[header + 3]]) as usize;
        header += 4 + words * 4;
    }
    if pkt.len() < header {
        return None;
    }
    Some(RtpInfo {
        pt,
        seq,
        payload: pkt[header..].to_vec(),
    })
}

pub async fn run(seconds: u64) -> Result<()> {
    let seconds = seconds.clamp(1, 60);
    let socket = UdpSocket::bind(("127.0.0.1", 0)).await?;
    let port = socket.local_addr()?.port();
    let cfg = PipelineConfig::test_pattern(
        Mode::R720p60,
        true,
        UdpTarget {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
        },
    );
    info!(
        "selftest: starting 1280x720p60 VA-API H.264 + AAC test pipeline to 127.0.0.1:{port} for {seconds}s"
    );
    validate_pipeline(cfg, seconds, true).await
}

/// Exercise the real desktop portal capture, PipeWire source, VA-API encoder
/// and AAC audio (captured from the current default sink's monitor) against a
/// local UDP receiver.
pub async fn run_capture(seconds: u64) -> Result<()> {
    let seconds = seconds.clamp(1, 60);
    let socket = UdpSocket::bind(("127.0.0.1", 0)).await?;
    let port = socket.local_addr()?.port();

    let missing = crate::media::missing_elements(false, true).map_err(|e| anyhow!("{e}"))?;
    if !missing.is_empty() {
        bail!("missing required GStreamer elements: {}", missing.join(", "));
    }

    info!("requesting screen capture permission (approve the GNOME screen share dialog)...");
    let mut portal = PortalSession::start()
        .await
        .map_err(|e| anyhow!("screen capture portal failed: {e}"))?;

    let audio_monitor = match audio::default_sink().await {
        Ok(sink) => Some(format!("{sink}.monitor")),
        Err(e) => {
            warn!("could not determine default audio sink ({e}); testing video only");
            None
        }
    };
    let audio_enabled = audio_monitor.is_some();
    let node_id = portal.node_id();
    let fd = portal
        .dup_fd_for_pipeline()
        .map_err(|e| anyhow!("could not duplicate portal PipeWire fd: {e}"))?;
    let cfg = PipelineConfig {
        mode: Mode::R720p60,
        bitrate_kbps: Mode::R720p60.default_bitrate_kbps(),
        audio_bitrate_bps: 128_000,
        source: PipelineSource::Portal {
            node_id,
            fd,
            audio_monitor,
        },
        target: UdpTarget {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
        },
        av_offset_ms: 0,
    };
    info!(
        "capture-selftest: streaming real screen capture to 127.0.0.1:{port} for {seconds}s (audio={audio_enabled})"
    );
    let result = validate_pipeline_with_socket(cfg, seconds, audio_enabled, socket).await;
    portal.close().await;
    result
}

async fn validate_pipeline(cfg: PipelineConfig, seconds: u64, with_audio: bool) -> Result<()> {
    let socket = UdpSocket::bind(("127.0.0.1", 0)).await?;
    let port = socket.local_addr()?.port();
    let mut cfg = cfg;
    cfg.target.port = port;
    validate_pipeline_with_socket(cfg, seconds, with_audio, socket).await
}

async fn validate_pipeline_with_socket(
    cfg: PipelineConfig,
    seconds: u64,
    with_audio: bool,
    socket: UdpSocket,
) -> Result<()> {
    let mut pipeline = MediaPipeline::build(&cfg).map_err(|e| anyhow!("{e}"))?;
    pipeline.start().map_err(|e| anyhow!("{e}"))?;

    let mut packets: Vec<RtpInfo> = Vec::new();
    let mut buf = vec![0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(
            remaining.min(Duration::from_millis(200)),
            socket.recv_from(&mut buf),
        )
        .await
        {
            Ok(Ok((n, _))) => {
                let info =
                    parse_rtp(&buf[..n]).ok_or_else(|| anyhow!("received invalid RTP packet"))?;
                packets.push(info);
            }
            Ok(Err(e)) => return Err(anyhow!("UDP receive failed: {e}")),
            Err(_) => {}
        }
        if let Some(err) = pipeline.poll_message() {
            pipeline.stop();
            bail!("{err}");
        }
    }
    let stats = pipeline.stats();
    pipeline.stop();
    drop(pipeline);

    if packets.len() < 50 {
        bail!(
            "selftest received only {} RTP packets in {}s (video_frames={}, audio_frames={})",
            packets.len(),
            seconds,
            stats.video_frames,
            stats.audio_frames
        );
    }
    let mut bad_pt = 0usize;
    let mut bad_size = 0usize;
    let mut max_ts_per_packet = 0usize;
    let mut seq_gaps = 0usize;
    for p in &packets {
        if p.pt != 33 {
            bad_pt += 1;
        }
        if p.payload.is_empty() || p.payload.len() % 188 != 0 {
            bad_size += 1;
        } else {
            max_ts_per_packet = max_ts_per_packet.max(p.payload.len() / 188);
        }
    }
    for w in packets.windows(2) {
        if w[1].seq != w[0].seq.wrapping_add(1) {
            seq_gaps += 1;
        }
    }

    let mut ts_bytes = Vec::new();
    for p in &packets {
        ts_bytes.extend_from_slice(&p.payload);
    }
    let mut ts_packets = 0usize;
    let mut bad_sync = 0usize;
    let mut video_ts = 0usize;
    let mut audio_ts = 0usize;
    let mut pcr_seen = 0usize;
    let mut pcr_values: Vec<u64> = Vec::new();
    for chunk in ts_bytes.chunks_exact(188) {
        ts_packets += 1;
        if chunk[0] != 0x47 {
            bad_sync += 1;
            continue;
        }
        let pid = ((chunk[1] & 0x1f) as u16) << 8 | chunk[2] as u16;
        if pid == 0x1011 {
            video_ts += 1;
        } else if pid == 0x1100 {
            audio_ts += 1;
        }
        let afc = (chunk[3] >> 4) & 0x03;
        if afc & 2 != 0 {
            let af_len = chunk[4] as usize;
            if af_len > 0 && chunk.len() > 11 && (chunk[5] & 0x10) != 0 {
                pcr_seen += 1;
                let base = ((chunk[6] as u64) << 25)
                    | ((chunk[7] as u64) << 17)
                    | ((chunk[8] as u64) << 9)
                    | ((chunk[9] as u64) << 1)
                    | ((chunk[10] as u64) >> 7);
                pcr_values.push(base);
            }
        }
    }
    let pcr_monotonic = pcr_values.windows(2).all(|w| w[1] >= w[0]);
    let elapsed = stats.elapsed.as_secs_f64().max(0.001);
    let mbps = stats.rtp_bytes as f64 * 8.0 / elapsed / 1_000_000.0;
    let fps = stats.video_frames as f64 / elapsed;
    let afps = stats.audio_frames as f64 / elapsed;

    println!("selftest report:");
    println!("  duration            : {:.2}s", elapsed);
    println!("  encoded video frames: {} ({:.1} fps)", stats.video_frames, fps);
    println!("  encoded audio frames: {} ({:.1} fps)", stats.audio_frames, afps);
    println!("  RTP packets         : {}", packets.len());
    println!("  RTP payload type    : 33 (MPEG-TS)");
    println!(
        "  TS packets          : {} (video {} / audio {})",
        ts_packets, video_ts, audio_ts
    );
    println!("  max TS/datagram     : {}", max_ts_per_packet);
    println!(
        "  PCR updates         : {} (monotonic={})",
        pcr_seen, pcr_monotonic
    );
    println!("  RTP sequence gaps   : {}", seq_gaps);
    println!("  measured RTP rate   : {:.2} Mbit/s", mbps);

    if bad_pt > 0 {
        bail!("{bad_pt} RTP packets had the wrong payload type (expected 33)");
    }
    if bad_size > 0 {
        bail!("{bad_size} RTP packets did not contain whole 188-byte TS packets");
    }
    if max_ts_per_packet > 7 {
        bail!("found {max_ts_per_packet} TS packets in one RTP datagram (WFD max is 7)");
    }
    if seq_gaps > 0 {
        bail!("detected {seq_gaps} RTP sequence gaps on loopback");
    }
    if bad_sync > 0 {
        bail!("{bad_sync} MPEG-TS packets lacked the 0x47 sync byte");
    }
    if video_ts == 0 {
        bail!("no MPEG-TS packets for WFD video PID 0x1011");
    }
    if with_audio && audio_ts == 0 {
        bail!("no MPEG-TS packets for WFD audio PID 0x1100");
    }
    if pcr_seen == 0 {
        bail!("no PCR found in the MPEG-TS stream");
    }
    if !pcr_monotonic {
        bail!("PCR values went backwards");
    }
    if stats.video_frames < seconds * 15 {
        bail!(
            "video encoder produced too few frames ({} in {}s); expected near 60 fps",
            stats.video_frames,
            seconds
        );
    }
    if with_audio && stats.audio_frames < seconds * 20 {
        bail!(
            "audio encoder produced too few frames ({} in {}s); expected near 47 fps",
            stats.audio_frames,
            seconds
        );
    }
    println!("SELFTEST PASSED");
    Ok(())
}
