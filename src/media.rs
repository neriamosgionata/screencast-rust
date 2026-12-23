//! GStreamer media pipeline: capture → VA-API H.264 encode → MPEG-TS →
//! RTP/UDP, plus optional AAC audio from a monitor source.
//!
//! Resource-conscious choices:
//! * hardware H.264 encode only (`vah264enc`, VA-API); no silent CPU fallback
//! * pre-encoder queue is leaky and tiny so slow encode drops frames instead
//!   of accumulating latency
//! * no retransmission / rtpbin machinery (WFD has no NACK)
//! * tiny, bounded queues around the muxer/payloader
//! * pad probes are only counter increments; no per-packet allocations

use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use tracing::{debug, info, warn};

use crate::wfd::params::Mode;

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("GStreamer initialization failed: {0}")]
    Init(String),
    #[error("GStreamer error: {0}")]
    Gst(#[from] gst::glib::Error),
    #[error("missing required GStreamer element(s): {0}")]
    MissingElements(String),
    #[error("GStreamer did not return a pipeline")]
    NotPipeline,
    #[error("pipeline state change failed: {0}")]
    StateChange(String),
    #[error("missing pipeline part: {0}")]
    MissingPart(String),
    #[error("pipeline runtime error: {0}")]
    Runtime(String),
}

#[derive(Debug, Clone)]
pub enum PipelineSource {
    /// Real capture: PipeWire node from the desktop portal + fd (dup'ed; the
    /// fd is owned by the pipeline) and optional PulseAudio monitor device
    /// for audio.
    Portal {
        node_id: u32,
        fd: RawFd,
        audio_monitor: Option<String>,
    },
    /// Synthetic sources for self-test without a portal or audio server.
    TestPattern { with_audio: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpTarget {
    pub host: IpAddr,
    pub port: u16,
}

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub mode: Mode,
    /// Video encoder target in kbit/s.
    pub bitrate_kbps: u32,
    /// AAC bitrate in bit/s.
    pub audio_bitrate_bps: u32,
    pub source: PipelineSource,
    pub target: UdpTarget,
    /// Shift audio timestamps by this many milliseconds (positive delays
    /// audio relative to video). Useful to compensate measured capture
    /// latency differences between audio and video.
    pub av_offset_ms: i32,
}

impl PipelineConfig {
    pub fn test_pattern(mode: Mode, with_audio: bool, target: UdpTarget) -> Self {
        PipelineConfig {
            mode,
            bitrate_kbps: mode.default_bitrate_kbps(),
            audio_bitrate_bps: 128_000,
            source: PipelineSource::TestPattern { with_audio },
            target,
            av_offset_ms: 0,
        }
    }
}

fn ensure_init() -> Result<(), MediaError> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    let res = INIT.get_or_init(|| gst::init().map_err(|e| e.to_string()));
    match res {
        Ok(()) => Ok(()),
        Err(e) => Err(MediaError::Init(e.clone())),
    }
}

#[derive(Debug, Clone)]
struct VaElements {
    encoder: String,
    postproc: String,
}

/// Path of the DRM render node used by the Wayland compositor (GNOME Shell).
/// Mutter's ScreenCast DMA-BUF buffers carry this GPU's format modifiers, so
/// VA-API postprocessing/encoding must use the same device to import them
/// zero-copy; otherwise PipeWire rejects negotiation with "no more input
/// formats". `SCREENSHARE_VA_DEVICE` overrides the detected path.
fn compositor_render_node() -> Option<String> {
    if let Ok(path) = std::env::var("SCREENSHARE_VA_DEVICE") {
        if !path.is_empty() {
            return Some(path);
        }
    }
    let uid = unsafe { libc::geteuid() };
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let pid = entry.file_name();
        let Some(pid) = pid.to_str() else { continue };
        if !pid.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let status = match fs::read_to_string(proc_dir.join("status")) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let same_uid = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|s| s.parse::<u32>().ok())
            == Some(uid);
        if !same_uid {
            continue;
        }
        let comm = fs::read_to_string(proc_dir.join("comm")).unwrap_or_default();
        if comm.trim() != "gnome-shell" {
            continue;
        }
        let Ok(fds) = fs::read_dir(proc_dir.join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            if let Some(name) = target.strip_prefix("/dev/dri/") {
                if name.starts_with("renderD") {
                    *counts.entry(target.into_owned()).or_default() += 1;
                }
            }
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(path, _)| path)
}

fn element_device_path(name: &str) -> Option<String> {
    let elem = gst::ElementFactory::make(name).name("va-probe").build().ok()?;
    if elem.find_property("device-path").is_none() {
        return None;
    }
    Some(elem.property::<String>("device-path"))
}

fn find_va_element(kind: &str, render_node: &str) -> Option<String> {
    let registry = gst::Registry::get();
    for feature in registry.features_by_plugin("va") {
        let Ok(factory) = feature.downcast::<gst::ElementFactory>() else {
            continue;
        };
        let name = factory.name().to_string();
        if !name.starts_with("va") || !name.ends_with(kind) {
            continue;
        }
        if element_device_path(&name).as_deref() == Some(render_node) {
            return Some(name);
        }
    }
    None
}

/// VA-API elements matching the compositor's render node. The GStreamer VA
/// plugin registers one element per DRM render node (the first as
/// `vah264enc`/`vapostproc`, additional ones prefixed with `renderDNNN`).
fn va_elements() -> &'static VaElements {
    static VA: OnceLock<VaElements> = OnceLock::new();
    VA.get_or_init(|| {
        let _ = ensure_init();
        if let Some(render_node) = compositor_render_node() {
            if let (Some(encoder), Some(postproc)) = (
                find_va_element("h264enc", &render_node),
                find_va_element("postproc", &render_node),
            ) {
                info!(
                    render_node = %render_node,
                    encoder = %encoder,
                    postproc = %postproc,
                    "using VA-API device matching the compositor"
                );
                return VaElements {
                    encoder,
                    postproc,
                };
            }
        }
        VaElements {
            encoder: "vah264enc".to_string(),
            postproc: "vapostproc".to_string(),
        }
    })
}

/// GStreamer elements required for a pipeline configuration.
pub fn required_elements(test_pattern: bool, with_audio: bool) -> Vec<String> {
    let va = va_elements();
    let mut elements = vec![
        va.encoder.clone(),
        "h264parse".to_string(),
        "mpegtsmux".to_string(),
        "rtpmp2tpay".to_string(),
        "udpsink".to_string(),
    ];
    if test_pattern {
        elements.push("videotestsrc".to_string());
    } else {
        elements.push("pipewiresrc".to_string());
        elements.push("capsfilter".to_string());
        elements.push("videorate".to_string());
        // Scaling + aspect-preserving borders + colour conversion are done on
        // the GPU by vapostproc (VA-API VPP), avoiding a CPU videoscale pass.
        // pipewiresrc receives DMA-BUF frames directly from Mutter.
        elements.push(va.postproc.clone());
    }
    if with_audio {
        elements.push("audioresample".to_string());
        elements.push("audioconvert".to_string());
        elements.push("avenc_aac".to_string());
        if test_pattern {
            elements.push("audiotestsrc".to_string());
        } else {
            elements.push("pulsesrc".to_string());
        }
    }
    elements
}

/// Check that all required elements are installed. Returns the missing names.
pub fn missing_elements(test_pattern: bool, with_audio: bool) -> Result<Vec<String>, MediaError> {
    ensure_init()?;
    Ok(required_elements(test_pattern, with_audio)
        .into_iter()
        .filter(|name| gst::ElementFactory::find(name).is_none())
        .map(|s| s.to_string())
        .collect())
}

fn encoder_properties(cfg: &PipelineConfig) -> String {
    let gop = cfg.mode.fps();
    format!(
        "bitrate={} key-int-max={} rate-control=cbr ref-frames=1 b-frames=0 num-slices=1 cabac=false dct8x8=false qos=true",
        cfg.bitrate_kbps, gop
    )
}

/// DMA-BUF caps accepted by the selected VA postprocessor on the compositor's
/// GPU. `pipewiresrc` needs explicit `format`/`drm-format` in its downstream
/// caps to negotiate DMA-BUF instead of SHM with Mutter; querying the
/// postprocessor template keeps modifiers/formats portable across drivers and
/// matches the GPU that produced the portal buffers.
fn dmabuf_filter_caps() -> Result<gst::Caps, MediaError> {
    let va = va_elements();
    let factory = gst::ElementFactory::find(&va.postproc)
        .ok_or_else(|| MediaError::MissingElements(va.postproc.clone()))?;
    let dmabuf = gst::Caps::builder("video/x-raw")
        .features(["memory:DMABuf"])
        .build();
    let caps = factory
        .static_pad_templates()
        .into_iter()
        .filter(|t| t.direction() == gst::PadDirection::Sink)
        .find_map(|t| {
            let inter = t.caps().intersect(&dmabuf);
            (!inter.is_empty()).then_some(inter)
        })
        .ok_or_else(|| {
            MediaError::Runtime(format!(
                "{} has no negotiated DMA-BUF sink caps",
                va.postproc
            ))
        })?;
    Ok(caps)
}

/// Build the gst-launch style pipeline description. Exposed for unit tests.
pub fn pipeline_description(cfg: &PipelineConfig) -> String {
    let mode = cfg.mode;
    let w = mode.width();
    let h = mode.height();
    let fps = mode.fps();
    let enc = encoder_properties(cfg);
    let host = match cfg.target.host {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    let port = cfg.target.port;
    let va = va_elements();
    let postproc = &va.postproc;
    let encoder = &va.encoder;
    // Mutter's DMA-BUF screen cast is damage-driven/variable-rate (and the
    // panel can be up to 165 Hz). Without keepalives the source can deliver
    // sparse bursts, making videorate emit catch-up bursts that the small
    // leaky encoder queue drops (encoded fps fell to ~40-50). Resending the
    // last PipeWire buffer at half the target frame interval fills idle gaps
    // safely below one frame period; when the screen updates faster,
    // videorate drops the excess frames.
    let keepalive_ms = (1000 / (fps.max(1) * 2)).max(1);

    let video_chain = match &cfg.source {
        PipelineSource::Portal { node_id, fd, .. } => format!(
            // DMA-BUF capture: Mutter 50.1's SHM screencast stream freezes
            // during fullscreen direct scanout (the stream gets no frames until
            // compositing resumes, e.g. mouse movement); DMA-BUF streams keep
            // updating. It also avoids the SHM copy before GPU processing.
            // `dmafilter` receives the runtime DMA-BUF caps supported by the VA
            // postprocessor on the compositor's GPU (built in
            // MediaPipeline::build) because pipewiresrc requires explicit
            // format/drm-format caps to offer DMA-BUF (a bare memory:DMABuf
            // filter is rejected by its caps sanitizer).
            "pipewiresrc name=vsrc path={node_id} fd={fd} do-timestamp=true keepalive-time={keepalive_ms} ! \
             capsfilter name=dmafilter ! \
             videorate ! \
             {postproc} add-borders=true ! \
             video/x-raw(memory:VAMemory),format=NV12,width={w},height={h},framerate={fps}/1 ! \
             queue name=vqueue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! \
             {encoder} name=venc {enc} ! \
             h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,profile=constrained-baseline ! \
             queue name=vmuxq max-size-buffers=32 max-size-bytes=0 max-size-time=0 ! \
             mux.sink_4113"
        ),
        PipelineSource::TestPattern { .. } => format!(
            "videotestsrc name=vsrc is-live=true pattern=smpte ! \
             video/x-raw,format=NV12,width={w},height={h},framerate={fps}/1 ! \
             queue name=vqueue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! \
             {encoder} name=venc {enc} ! \
             h264parse config-interval=-1 ! \
             video/x-h264,stream-format=byte-stream,profile=constrained-baseline ! \
             queue name=vmuxq max-size-buffers=32 max-size-bytes=0 max-size-time=0 ! \
             mux.sink_4113"
        ),
    };

    let audio_chain = match &cfg.source {
        PipelineSource::Portal {
            audio_monitor: Some(device),
            ..
        } => Some(format!(
            "pulsesrc name=asrc device={device} do-timestamp=true client-name=screenshare ! \
             audioresample ! audioconvert ! \
             avenc_aac name=aenc bitrate={} ! \
             audio/mpeg,channels=2,rate=48000 ! \
             queue name=amuxq max-size-buffers=64 max-size-bytes=0 max-size-time=150000000 ! \
             mux.sink_4352",
            cfg.audio_bitrate_bps
        )),
        PipelineSource::TestPattern { with_audio: true } => Some(format!(
            "audiotestsrc name=asrc is-live=true wave=sine ! \
             audio/x-raw,format=S16LE,rate=48000,channels=2 ! \
             audioresample ! audioconvert ! \
             avenc_aac name=aenc bitrate={} ! \
             audio/mpeg,channels=2,rate=48000 ! \
             queue name=amuxq max-size-buffers=64 max-size-bytes=0 max-size-time=150000000 ! \
             mux.sink_4352",
            cfg.audio_bitrate_bps
        )),
        _ => None,
    };

    // Do not pace with `udpsink sync=true max-bitrate=...`: GstBaseSink's byte
    // limiter serializes buffers at the cap, so the large 1 s IDR keyframe
    // backs up the queue and delays subsequent video and audio packets every
    // second. Send RTP immediately instead; the payloader already keeps
    // packetisation minimal (7 TS packets/RTP, no RTP extensions).
    //
    // Use a 1 MiB socket send buffer: a keyframe burst is ~170 RTP packets and
    // skb truesize exceeds the default 208 KiB Linux socket limit, causing
    // udpsink send errors (dropped RTP packets) and artifacts every GOP.
    let tail = format!(
        "mpegtsmux name=mux alignment=7 ! \
         queue name=payq max-size-buffers=16 max-size-bytes=0 max-size-time=0 ! \
         rtpmp2tpay name=pay ssrc=1 pt=33 perfect-rtptime=false timestamp-offset=0 seqnum-offset=0 mtu=1400 auto-header-extension=false ! \
         udpsink name=usink host={host} port={port} sync=false async=false qos-dscp=34 buffer-size=1048576"
    );

    match audio_chain {
        Some(audio) => format!("{video_chain} {audio} {tail}"),
        None => format!("{video_chain} {tail}"),
    }
}

#[derive(Default)]
struct Counters {
    video_frames: AtomicU64,
    audio_frames: AtomicU64,
    rtp_packets: AtomicU64,
    rtp_bytes: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StatsSnapshot {
    pub video_frames: u64,
    pub audio_frames: u64,
    pub rtp_packets: u64,
    pub rtp_bytes: u64,
    pub elapsed: Duration,
}

pub struct MediaPipeline {
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    counters: Arc<Counters>,
    started: Instant,
    mode: Mode,
    audio_enabled: bool,
    av_offset_ms: i32,
}

impl MediaPipeline {
    /// Build the pipeline (does not start streaming yet).
    pub fn build(cfg: &PipelineConfig) -> Result<Self, MediaError> {
        ensure_init()?;
        let is_test = matches!(cfg.source, PipelineSource::TestPattern { .. });
        let audio_enabled = match &cfg.source {
            PipelineSource::Portal { audio_monitor, .. } => audio_monitor.is_some(),
            PipelineSource::TestPattern { with_audio } => *with_audio,
        };
        let missing = missing_elements(is_test, audio_enabled)?;
        if !missing.is_empty() {
            return Err(MediaError::MissingElements(missing.join(", ")));
        }

        let desc = pipeline_description(cfg);
        debug!(description = %desc, "building GStreamer pipeline");
        let element = gst::parse::launch(&desc)
            .map_err(|e| MediaError::Runtime(format!("failed to parse pipeline: {e}")))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| MediaError::NotPipeline)?;
        let bus = pipeline
            .bus()
            .ok_or_else(|| MediaError::MissingPart("pipeline bus".to_string()))?;

        if let Some(filter) = pipeline.by_name("dmafilter") {
            filter.set_property("caps", &dmabuf_filter_caps()?);
        }

        let counters = Arc::new(Counters::default());

        // Encoded video frame counter.
        let venc_src = pipeline
            .by_name("venc")
            .and_then(|e| e.static_pad("src"))
            .ok_or_else(|| MediaError::MissingPart("venc.src pad".to_string()))?;
        let c = counters.clone();
        let _ = venc_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            if info.buffer().is_some() {
                c.video_frames.fetch_add(1, Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });

        if audio_enabled {
            let aenc_src = pipeline
                .by_name("aenc")
                .and_then(|e| e.static_pad("src"))
                .ok_or_else(|| MediaError::MissingPart("aenc.src pad".to_string()))?;
            let c = counters.clone();
            let _ = aenc_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
                if info.buffer().is_some() {
                    c.audio_frames.fetch_add(1, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            });

            if cfg.av_offset_ms != 0 {
                let amuxq_src = pipeline
                    .by_name("amuxq")
                    .and_then(|e| e.static_pad("src"))
                    .ok_or_else(|| MediaError::MissingPart("amuxq.src pad".to_string()))?;
                let offset_ns = cfg.av_offset_ms as i128 * 1_000_000;
                let _ = amuxq_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
                    if let Some(buf) = info.buffer_mut() {
                        if let Some(buf) = buf.get_mut() {
                            if let Some(pts) = buf.pts() {
                                let shifted = (pts.nseconds() as i128 + offset_ns).max(0) as u64;
                                buf.set_pts(Some(gst::ClockTime::from_nseconds(shifted)));
                            }
                            if let Some(dts) = buf.dts() {
                                let shifted = (dts.nseconds() as i128 + offset_ns).max(0) as u64;
                                buf.set_dts(Some(gst::ClockTime::from_nseconds(shifted)));
                            }
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
        }

        // RTP packet / byte counters.
        let pay_src = pipeline
            .by_name("pay")
            .and_then(|e| e.static_pad("src"))
            .ok_or_else(|| MediaError::MissingPart("pay.src pad".to_string()))?;
        let c = counters.clone();
        let _ = pay_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            if let Some(buf) = info.buffer() {
                c.rtp_packets.fetch_add(1, Ordering::Relaxed);
                c.rtp_bytes.fetch_add(buf.size() as u64, Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });

        Ok(MediaPipeline {
            pipeline,
            bus,
            counters,
            started: Instant::now(),
            mode: cfg.mode,
            audio_enabled,
            av_offset_ms: cfg.av_offset_ms,
        })
    }

    /// Transition the pipeline to PLAYING.
    pub fn start(&mut self) -> Result<(), MediaError> {
        match self.pipeline.set_state(gst::State::Playing) {
            Ok(_) => {
                // Start the elapsed/fps window once PLAYING is reached; the
                // state change itself waits for live capture negotiation.
                self.started = Instant::now();
                info!(
                    mode = %self.mode,
                    audio = self.audio_enabled,
                    av_offset_ms = self.av_offset_ms,
                    "media pipeline started"
                );
                Ok(())
            }
            Err(e) => {
                // The element that failed posts a detailed ERROR message on
                // the bus; prefer it over the opaque StateChangeError enum.
                let detail = self
                    .poll_message()
                    .unwrap_or_else(|| format!("{e:?}"));
                let _ = self.pipeline.set_state(gst::State::Null);
                Err(MediaError::StateChange(detail))
            }
        }
    }

    /// Stop and release pipeline resources.
    pub fn stop(&mut self) {
        match self.pipeline.set_state(gst::State::Null) {
            Ok(_) => {
                // Wait (bounded) for the pipeline to actually reach NULL so
                // devices and threads are released.
                let _ = self
                    .pipeline
                    .state(gst::ClockTime::from_seconds(2));
            }
            Err(e) => warn!("error stopping media pipeline: {e:?}"),
        }
    }

    /// Check the GStreamer bus for fatal errors or EOS. Non-fatal messages
    /// are drained so the bus queue cannot grow without bound.
    pub fn poll_message(&self) -> Option<String> {
        let msg = self
            .bus
            .pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]);
        let msg = msg?;
        match msg.view() {
            gst::MessageView::Error(err) => {
                let src = err
                    .src()
                    .map(|s| s.path_string().to_string())
                    .unwrap_or_else(|| "pipeline".to_string());
                let debug_info = err.debug().map(|d| format!(" ({d})")).unwrap_or_default();
                Some(format!("GStreamer error from {src}: {}{debug_info}", err.error()))
            }
            gst::MessageView::Eos(_) => Some("GStreamer pipeline reached end of stream".to_string()),
            _ => None,
        }
    }

    /// Request an IDR frame on the next encoded picture (M13 from the sink).
    pub fn force_keyframe(&self) -> bool {
        let Some(vmuxq) = self.pipeline.by_name("vmuxq") else {
            return false;
        };
        let Some(pad) = vmuxq.static_pad("src") else {
            return false;
        };
        let event = gst_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .count(0)
            .build();
        pad.send_event(event)
    }

    pub fn stats(&self) -> StatsSnapshot {
        StatsSnapshot {
            video_frames: self.counters.video_frames.load(Ordering::Relaxed),
            audio_frames: self.counters.audio_frames.load(Ordering::Relaxed),
            rtp_packets: self.counters.rtp_packets.load(Ordering::Relaxed),
            rtp_bytes: self.counters.rtp_bytes.load(Ordering::Relaxed),
            elapsed: self.started.elapsed(),
        }
    }

}

impl Drop for MediaPipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::net::UdpSocket;

    #[test]
    fn description_has_wfd_pids_and_expected_properties() {
        let cfg = PipelineConfig {
            mode: Mode::P720_60,
            bitrate_kbps: 7000,
            audio_bitrate_bps: 128_000,
            source: PipelineSource::TestPattern { with_audio: true },
            target: UdpTarget {
                host: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 54321,
            },
            av_offset_ms: 0,
        };
        let desc = pipeline_description(&cfg);
        let va = va_elements();
        assert!(desc.contains("videotestsrc"));
        assert!(desc.contains(&format!(
            "{} name=venc bitrate=7000 key-int-max=60",
            va.encoder
        )));
        assert!(desc.contains("mux.sink_4113"));
        assert!(desc.contains("mux.sink_4352"));
        assert!(desc.contains("mpegtsmux name=mux alignment=7"));
        assert!(desc.contains("rtpmp2tpay name=pay ssrc=1 pt=33"));
        assert!(desc.contains("mtu=1400"));
        assert!(desc.contains("auto-header-extension=false"));
        // Deliver frames immediately: byte-rate pacing at the sink queues
        // keyframes and adds a deterministic per-keyframe delay to A/V.
        assert!(desc.contains("sync=false async=false qos-dscp=34 buffer-size=1048576"));
        assert!(!desc.contains("max-bitrate"));
        assert!(desc.contains("port=54321"));
        assert!(!desc.contains("x264enc"));
    }


    #[test]
    fn portal_description_uses_dmabuf_capture_without_intervideo() {
        let cfg = PipelineConfig {
            mode: Mode::P1080_60,
            bitrate_kbps: 16000,
            audio_bitrate_bps: 128_000,
            source: PipelineSource::Portal {
                node_id: 42,
                fd: 7,
                audio_monitor: Some("screenshare_cast_1.monitor".into()),
            },
            target: UdpTarget {
                host: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 54321,
            },
            av_offset_ms: 0,
        };
        let desc = pipeline_description(&cfg);
        // DMA-BUF capture avoids the Mutter SHM direct-scanout freeze and
        // keeps the capture path copy-free.
        assert!(desc.contains(
            "pipewiresrc name=vsrc path=42 fd=7 do-timestamp=true keepalive-time=8"
        ));
        assert!(desc.contains("capsfilter name=dmafilter"));
        assert!(!desc.contains("intervideosink"));
        assert!(!desc.contains("intervideosrc"));
        assert!(desc.contains("videorate"));
        // Scaling/CSC must happen on the GPU (vapostproc), not CPU videoscale.
        let va = va_elements();
        assert!(desc.contains(&format!("{} add-borders=true", va.postproc)));
        assert!(!desc.contains("videoscale"));
        assert!(desc.contains(
            "video/x-raw(memory:VAMemory),format=NV12,width=1920,height=1080,framerate=60/1"
        ));
        assert!(desc.contains("pulsesrc name=asrc device=screenshare_cast_1.monitor"));
    }

    #[test]
    fn dmabuf_filter_caps_are_explicit_and_negotiable() {
        ensure_init().expect("gst init");
        let caps = dmabuf_filter_caps().expect("vapostproc DMA-BUF caps");
        let text = caps.to_string();
        assert!(text.contains("memory:DMABuf"), "{text}");
        assert!(text.contains("DMA_DRM"), "{text}");
        assert!(text.contains("drm-format"), "{text}");
    }

    #[test]
    fn description_omits_audio_when_disabled() {
        let cfg = PipelineConfig {
            mode: Mode::P720_30,
            bitrate_kbps: 4000,
            audio_bitrate_bps: 128_000,
            source: PipelineSource::TestPattern { with_audio: false },
            target: UdpTarget {
                host: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 54321,
            },
            av_offset_ms: 0,
        };
        let desc = pipeline_description(&cfg);
        assert!(!desc.contains("audiotestsrc"));
        assert!(!desc.contains("mux.sink_4352"));
        assert!(desc.contains("key-int-max=30"));
    }

    // ---- loopback RTP/MPEG-TS analysis helpers ----

    struct Rtp {
        pt: u8,
        seq: u16,
        payload: Vec<u8>,
    }

    fn parse_rtp(pkt: &[u8]) -> Option<Rtp> {
        if pkt.len() < 12 {
            return None;
        }
        let version = pkt[0] >> 6;
        if version != 2 {
            return None;
        }
        let csrc_count = (pkt[0] & 0x0f) as usize;
        let has_ext = (pkt[0] & 0x10) != 0;
        let pt = pkt[1] & 0x7f;
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        let mut header = 12 + csrc_count * 4;
        if has_ext {
            if pkt.len() < header + 4 {
                return None;
            }
            let words = u16::from_be_bytes([pkt[header + 2], pkt[header + 3]]) as usize;
            header += 4 + words * 4;
        }
        if pkt.len() < header {
            return None;
        }
        Some(Rtp {
            pt,
            seq,
            payload: pkt[header..].to_vec(),
        })
    }

    struct TsAnalysis {
        pids: std::collections::BTreeSet<u16>,
        pcr_values: Vec<u64>,
        video_pts: Vec<u64>,
        audio_pts: Vec<u64>,
        packets: usize,
    }

    fn parse_pts(pes: &[u8]) -> Option<u64> {
        if pes.len() < 14 {
            return None;
        }
        if pes[0] != 0 || pes[1] != 0 || pes[2] != 1 {
            return None;
        }
        let flags = pes[7];
        if flags & 0x80 == 0 {
            return None;
        }
        let b0 = pes[9] as u64;
        let b1 = pes[10] as u64;
        let b2 = pes[11] as u64;
        let b3 = pes[12] as u64;
        let b4 = pes[13] as u64;
        Some(((b0 >> 1) & 0x07) << 30 | b1 << 22 | ((b2 >> 1) & 0x7f) << 15 | b3 << 7 | ((b4 >> 1) & 0x7f))
    }

    fn analyze_ts(ts: &[u8]) -> TsAnalysis {
        let mut pids = std::collections::BTreeSet::new();
        let mut pcr_values = Vec::new();
        let mut video_pts = Vec::new();
        let mut audio_pts = Vec::new();
        let mut packets = 0usize;
        for packet in ts.chunks_exact(188) {
            if packet[0] != 0x47 {
                continue;
            }
            packets += 1;
            let pid = ((packet[1] & 0x1f) as u16) << 8 | packet[2] as u16;
            pids.insert(pid);
            let pusi = packet[1] & 0x40 != 0;
            let afc = (packet[3] >> 4) & 0x03;
            let mut payload_offset = 4usize;
            if afc & 2 != 0 {
                let af_len = packet[4] as usize;
                if af_len > 0 && packet.len() > 5 + 6 && (packet[5] & 0x10) != 0 {
                    // PCR flag set: 33-bit base + 9-bit extension + reserved.
                    let base = ((packet[6] as u64) << 25)
                        | ((packet[7] as u64) << 17)
                        | ((packet[8] as u64) << 9)
                        | ((packet[9] as u64) << 1)
                        | ((packet[10] as u64) >> 7);
                    pcr_values.push(base);
                }
                payload_offset = 5 + af_len;
            }
            if afc & 1 == 0 || payload_offset >= packet.len() {
                continue;
            }
            if pusi && (pid == 0x1011 || pid == 0x1100) {
                let pes = &packet[payload_offset..];
                if let Some(pts) = parse_pts(pes) {
                    if pid == 0x1011 {
                        video_pts.push(pts);
                    } else {
                        audio_pts.push(pts);
                    }
                }
            }
        }
        TsAnalysis {
            pids,
            pcr_values,
            video_pts,
            audio_pts,
            packets,
        }
    }

    fn is_monotonic(values: &[u64]) -> bool {
        values.windows(2).all(|w| w[1] >= w[0])
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_pattern_pipeline_emits_valid_wfd_rtp_and_mpeg_ts() {
        // Receive RTP on localhost and validate the full wire format.
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.expect("bind udp");
        let port = socket.local_addr().unwrap().port();
        let cfg = PipelineConfig::test_pattern(
            Mode::P480_60,
            true,
            UdpTarget {
                host: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
            },
        );
        let mut pipeline = MediaPipeline::build(&cfg).expect("build pipeline");
        pipeline.start().expect("start pipeline");

        let mut pkts: Vec<Rtp> = Vec::new();
        let mut buf = vec![0u8; 4096];
        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining.min(Duration::from_millis(500)), socket.recv_from(&mut buf)).await {
                Ok(Ok((n, _from))) => {
                    let parsed = parse_rtp(&buf[..n]).expect("valid RTP packet");
                    pkts.push(parsed);
                }
                Ok(Err(e)) => panic!("udp recv error: {e}"),
                Err(_) => {}
            }
            if let Some(err) = pipeline.poll_message() {
                panic!("pipeline failed during test: {err}");
            }
        }
        let stats = pipeline.stats();
        pipeline.stop();
        drop(pipeline);

        eprintln!(
            "loopback test: rtp_packets={} video_frames={} audio_frames={} bytes={}",
            pkts.len(),
            stats.video_frames,
            stats.audio_frames,
            stats.rtp_bytes
        );

        assert!(pkts.len() > 100, "expected >100 RTP packets, got {}", pkts.len());
        assert!(stats.video_frames > 20, "expected encoded video frames, got {}", stats.video_frames);
        assert!(stats.audio_frames > 5, "expected encoded audio frames, got {}", stats.audio_frames);

        // RTP header invariants.
        for p in &pkts {
            assert_eq!(p.pt, 33, "RTP payload type must be MPEG-TS (33)");
            assert!(!p.payload.is_empty());
            assert_eq!(p.payload.len() % 188, 0, "RTP payload must be whole TS packets");
            assert!(p.payload.len() / 188 <= 7, "at most 7 TS packets per datagram");
        }
        // Sequence continuity (allow wrap).
        let mut missing = 0usize;
        for w in pkts.windows(2) {
            let expected = w[0].seq.wrapping_add(1);
            if w[1].seq != expected {
                missing += 1;
            }
        }
        assert_eq!(missing, 0, "RTP sequence gaps on loopback: {missing}");

        // Reassemble TS and check WFD layout.
        let mut ts = Vec::new();
        for p in &pkts {
            ts.extend_from_slice(&p.payload);
        }
        let analysis = analyze_ts(&ts);
        assert!(analysis.packets > 100, "expected TS packets, got {}", analysis.packets);
        assert!(analysis.pids.contains(&0x1011), "missing WFD video PID 0x1011: {:?}", analysis.pids);
        assert!(analysis.pids.contains(&0x1100), "missing WFD audio PID 0x1100: {:?}", analysis.pids);
        assert!(!analysis.pcr_values.is_empty(), "no PCR found in MPEG-TS");
        assert!(is_monotonic(&analysis.pcr_values), "PCR is not monotonic");
        assert!(analysis.video_pts.len() > 10, "too few video PES/PTS: {}", analysis.video_pts.len());
        assert!(analysis.audio_pts.len() > 5, "too few audio PES/PTS: {}", analysis.audio_pts.len());
        assert!(is_monotonic(&analysis.video_pts), "video PTS not monotonic");
        assert!(is_monotonic(&analysis.audio_pts), "audio PTS not monotonic");
    }
}
