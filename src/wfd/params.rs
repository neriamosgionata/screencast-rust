//! WFD capability negotiation (M3 query/response and M4 selection).
//!
//! The formats here are the ones used on the wire by GNOME Network Displays
//! against Fire TV. The M4 `wfd_video_formats` value keeps the two leading
//! zero tokens plus the 11-token codec descriptor that Fire TV expects.

use std::fmt;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParamsError {
    #[error("sink did not advertise RTP ports (wfd_client_rtp_ports missing)")]
    MissingRtpPorts,
    #[error("invalid wfd_client_rtp_ports value: {0}")]
    InvalidRtpPorts(String),
    #[error("sink requested a secondary/audio-only RTP port (rtp-port0=0), which is unsupported")]
    SecondarySinkOnly,
    #[error("sink did not advertise usable video formats (wfd_video_formats missing or invalid)")]
    MissingVideoFormats,
    #[error("sink did not advertise AAC audio and audio is enabled; use --no-audio for video only")]
    NoAacAudio,
    #[error("sink does not support requested mode {0}; supported CEA modes: {1}")]
    ModeUnsupported(Mode, String),
}

/// Video modes supported by this sender. Only CEA table entries are offered,
/// because those are the modes defined as mandatory/common for Miracast
/// sinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    R480p60,
    R720p30,
    R720p60,
    R1080p30,
    R1080p60,
}

impl Mode {
    pub const ALL: [Mode; 5] = [
        Mode::R480p60,
        Mode::R720p30,
        Mode::R720p60,
        Mode::R1080p30,
        Mode::R1080p60,
    ];

    pub fn bit(self) -> u32 {
        match self {
            Mode::R480p60 => 1 << 0,
            Mode::R720p30 => 1 << 5,
            Mode::R720p60 => 1 << 6,
            Mode::R1080p30 => 1 << 7,
            Mode::R1080p60 => 1 << 8,
        }
    }

    pub fn width(self) -> u32 {
        match self {
            Mode::R480p60 => 640,
            Mode::R720p30 | Mode::R720p60 => 1280,
            Mode::R1080p30 | Mode::R1080p60 => 1920,
        }
    }

    pub fn height(self) -> u32 {
        match self {
            Mode::R480p60 => 480,
            Mode::R720p30 | Mode::R720p60 => 720,
            Mode::R1080p30 | Mode::R1080p60 => 1080,
        }
    }

    pub fn fps(self) -> u32 {
        match self {
            Mode::R480p60 | Mode::R720p60 | Mode::R1080p60 => 60,
            Mode::R720p30 | Mode::R1080p30 => 30,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::R480p60 => "640x480p60",
            Mode::R720p30 => "1280x720p30",
            Mode::R720p60 => "1280x720p60",
            Mode::R1080p30 => "1920x1080p30",
            Mode::R1080p60 => "1920x1080p60",
        }
    }

    /// Default video bitrate in kbit/s for each mode.
    pub fn default_bitrate_kbps(self) -> u32 {
        match self {
            Mode::R480p60 => 2000,
            Mode::R720p30 => 4000,
            Mode::R720p60 => 7000,
            Mode::R1080p30 => 10000,
            Mode::R1080p60 => 16000,
        }
    }

    /// Parse CLI aliases such as `720p60` or `1080p30`.
    pub fn from_cli(value: &str) -> Option<Mode> {
        match value.trim().to_ascii_lowercase().as_str() {
            "480p60" | "640x480p60" | "640x480" => Some(Mode::R480p60),
            "720p30" | "1280x720p30" => Some(Mode::R720p30),
            "720p60" | "720p" | "1280x720p60" | "1280x720" => Some(Mode::R720p60),
            "1080p30" | "1920x1080p30" => Some(Mode::R1080p30),
            "1080p60" | "1080p" | "1920x1080p60" | "1920x1080" => Some(Mode::R1080p60),
            _ => None,
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoCodec {
    pub profile: u32,
    pub level: u32,
    pub cea_sup: u32,
    pub vesa_sup: u32,
    pub hh_sup: u32,
    pub latency: u32,
    pub min_slice_size: u32,
    pub max_slice_num: u32,
    pub max_slice_size_ratio: u32,
    pub frame_skipping_allowed: bool,
}

impl VideoCodec {
    pub fn supports_constrained_baseline(&self) -> bool {
        self.profile & 0x01 != 0
    }

    pub fn supports_mode(&self, mode: Mode) -> bool {
        self.supports_constrained_baseline() && (self.cea_sup & mode.bit()) != 0
    }

}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCodec {
    pub kind: String,
    pub modes: u32,
    pub latency_ms: u32,
}

impl AudioCodec {
    pub fn supports_aac_lc_48k_stereo(&self) -> bool {
        self.kind.eq_ignore_ascii_case("AAC") && (self.modes & 0x01) != 0
    }
}

/// Parse a strictly-hex token (with optional 0x prefix).
fn parse_hex(token: &str) -> Result<u32, String> {
    let t = token.trim();
    let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u32::from_str_radix(t, 16).map_err(|_| format!("invalid hex value '{token}'"))
}

/// Split a string into first whitespace-delimited token, second token, and
/// the trimmed remainder. Returns `None` if fewer than two tokens exist.
fn split_first_two(value: &str) -> Option<(&str, &str, &str)> {
    let bytes = value.as_bytes();
    let mut i = 0;
    let skip_ws = |mut i: usize| {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    i = skip_ws(i);
    let t1_start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == t1_start {
        return None;
    }
    let t1_end = i;
    i = skip_ws(i);
    let t2_start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == t2_start {
        return None;
    }
    let t2_end = i;
    i = skip_ws(i);
    Some((&value[t1_start..t1_end], &value[t2_start..t2_end], &value[i..]))
}

fn parse_video_descriptor(desc: &str) -> Result<VideoCodec, String> {
    let tokens: Vec<&str> = desc.split_whitespace().collect();
    if tokens.len() < 9 {
        return Err(format!("video codec descriptor has too few tokens: '{desc}'"));
    }
    let profile = parse_hex(tokens[0])?;
    let level = parse_hex(tokens[1])?;
    if level > 0xff {
        return Err(format!("unreasonable H.264 level 0x{level:X}"));
    }
    let cea_sup = parse_hex(tokens[2])?;
    let vesa_sup = parse_hex(tokens[3])?;
    let hh_sup = parse_hex(tokens[4])?;
    let latency = parse_hex(tokens[5])?;
    let min_slice_size = parse_hex(tokens[6])?;
    let slice_caps = parse_hex(tokens[7])?;
    let frame_rate_ctrl = parse_hex(tokens[8])?;
    let max_slice_num = (slice_caps & 0x1ff) + 1;
    let max_slice_size_ratio = (slice_caps >> 10) & 0x7;
    Ok(VideoCodec {
        profile,
        level,
        cea_sup,
        vesa_sup,
        hh_sup,
        latency,
        min_slice_size,
        max_slice_num,
        max_slice_size_ratio,
        frame_skipping_allowed: (frame_rate_ctrl & 0x1) != 0,
    })
}

fn parse_audio_descriptor(desc: &str) -> Result<AudioCodec, String> {
    let tokens: Vec<&str> = desc.split_whitespace().collect();
    if tokens.len() < 3 {
        return Err(format!("audio codec descriptor has too few tokens: '{desc}'"));
    }
    let modes = parse_hex(tokens[1])?;
    let latency_units = parse_hex(tokens[2])?;
    Ok(AudioCodec {
        kind: tokens[0].to_ascii_uppercase(),
        modes,
        latency_ms: latency_units.saturating_mul(5),
    })
}

/// Capabilities reported by the sink in its M3 response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkParams {
    pub rtp_port0: u16,
    pub rtp_port1: u16,
    pub video_codecs: Vec<VideoCodec>,
    pub audio_codecs: Vec<AudioCodec>,
    pub idr_request_capability: bool,
    pub has_rtp_ports: bool,
}

/// Split a parameter-body line into key/value. WFD uses `key: value`; the
/// alternate `key=value` form is accepted for simple test sinks.
fn split_param_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    if let Some((k, v)) = line.split_once(':') {
        return Some((k.trim(), v.trim()));
    }
    line.split_once('=').map(|(k, v)| (k.trim(), v.trim()))
}

fn parse_rtp_ports(value: &str) -> Result<(u16, u16), ParamsError> {
    // Standard WFD form: RTP/AVP/UDP;unicast <port0> <port1> mode=play
    let tokens: Vec<&str> = value.split_whitespace().collect();
    if tokens.len() >= 4 && tokens[0].eq_ignore_ascii_case("RTP/AVP/UDP;unicast") {
        let p0: u16 = tokens[1]
            .parse()
            .map_err(|_| ParamsError::InvalidRtpPorts(value.to_string()))?;
        let p1: u16 = tokens[2]
            .parse()
            .map_err(|_| ParamsError::InvalidRtpPorts(value.to_string()))?;
        if !tokens[3].eq_ignore_ascii_case("mode=play") {
            return Err(ParamsError::InvalidRtpPorts(value.to_string()));
        }
        return Ok((p0, p1));
    }
    // Tolerate semicolon-separated rtp-port0/rtp-port1 forms emitted by
    // some test tools.
    let mut p0 = None;
    let mut p1 = None;
    for part in value.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            let k = k.trim().to_ascii_lowercase();
            if k == "rtp-port0" || k == "client_port" {
                p0 = v.trim().parse::<u16>().ok();
            } else if k == "rtp-port1" {
                p1 = v.trim().parse::<u16>().ok();
            }
        }
    }
    match (p0, p1) {
        (Some(p0), Some(p1)) => Ok((p0, p1)),
        (Some(p0), None) => Ok((p0, 0)),
        _ => Err(ParamsError::InvalidRtpPorts(value.to_string())),
    }
}

impl SinkParams {
    /// Parse the body of the sink's M3 `GET_PARAMETER` response (or the
    /// body of an M3 response captured from the wire).
    pub fn parse(body: &str) -> Result<Self, ParamsError> {
        let mut params = SinkParams::default();
        let mut have_video = false;
        let mut video_seen = false;

        for line in body.lines() {
            let Some((key, value)) = split_param_line(line) else {
                continue;
            };
            let key = key.to_ascii_lowercase();
            match key.as_str() {
                "wfd_client_rtp_ports" => {
                    if value.eq_ignore_ascii_case("none") {
                        continue;
                    }
                    let (p0, p1) = parse_rtp_ports(value)?;
                    params.rtp_port0 = p0;
                    params.rtp_port1 = p1;
                    params.has_rtp_ports = true;
                }
                "wfd_video_formats" => {
                    video_seen = true;
                    if value.eq_ignore_ascii_case("none") {
                        continue;
                    }
                    let Some((native, preferred, rest)) = split_first_two(value) else {
                        return Err(ParamsError::MissingVideoFormats);
                    };
                    let _ = parse_hex(native).map_err(|_| ParamsError::MissingVideoFormats)?;
                    let _ = parse_hex(preferred).map_err(|_| ParamsError::MissingVideoFormats)?;
                    for descriptor in rest.split(',') {
                        let descriptor = descriptor.trim();
                        if descriptor.is_empty() {
                            continue;
                        }
                        if let Ok(codec) = parse_video_descriptor(descriptor) {
                            params.video_codecs.push(codec);
                        }
                    }
                    have_video = !params.video_codecs.is_empty();
                }
                "wfd_audio_codecs" => {
                    params.audio_codecs.clear();
                    if value.eq_ignore_ascii_case("none") {
                        continue;
                    }
                    for descriptor in value.split(',') {
                        let descriptor = descriptor.trim();
                        if descriptor.is_empty() {
                            continue;
                        }
                        if let Ok(codec) = parse_audio_descriptor(descriptor) {
                            params.audio_codecs.push(codec);
                        }
                    }
                }
                "wfd_idr_request_capability" => {
                    params.idr_request_capability = value == "1";
                }
                _ => {}
            }
        }

        if !params.has_rtp_ports {
            return Err(ParamsError::MissingRtpPorts);
        }
        if !video_seen || !have_video {
            return Err(ParamsError::MissingVideoFormats);
        }
        Ok(params)
    }

    /// Nested-list of supported CEA modes across all CBP-capable codecs.
    pub fn supported_modes(&self) -> Vec<Mode> {
        let mut out = Vec::new();
        for mode in Mode::ALL {
            if self.video_codecs.iter().any(|c| c.supports_mode(mode)) && !out.contains(&mode) {
                out.push(mode);
            }
        }
        out
    }

    /// Choose the video codec with a usable resolution and the AAC audio
    /// codec (optional when `with_audio` is false).
    pub fn select(&self, mode: Mode, with_audio: bool) -> Result<SelectedFormats, ParamsError> {
        if self.rtp_port0 == 0 {
            return Err(ParamsError::SecondarySinkOnly);
        }
        let mut candidates: Vec<VideoCodec> = self
            .video_codecs
            .iter()
            .copied()
            .filter(|c| c.supports_mode(mode))
            .collect();
        if candidates.is_empty() {
            let supported = self.supported_modes();
            let list = if supported.is_empty() {
                "none".to_string()
            } else {
                supported
                    .iter()
                    .map(|m| m.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(ParamsError::ModeUnsupported(mode, list));
        }
        // Prefer the highest advertised level.
        candidates.sort_by_key(|c| c.level);
        let video = *candidates.last().expect("non-empty");

        let audio = if with_audio {
            let selected = self
                .audio_codecs
                .iter()
                .find(|c| c.supports_aac_lc_48k_stereo())
                .cloned();
            match selected {
                Some(a) => Some(a),
                None => return Err(ParamsError::NoAacAudio),
            }
        } else {
            None
        };

        Ok(SelectedFormats {
            video,
            mode,
            audio,
            rtp_port0: self.rtp_port0,
            rtp_port1: self.rtp_port1,
            idr_request_capability: self.idr_request_capability,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedFormats {
    pub video: VideoCodec,
    pub mode: Mode,
    pub audio: Option<AudioCodec>,
    pub rtp_port0: u16,
    pub rtp_port1: u16,
    pub idr_request_capability: bool,
}

impl SelectedFormats {
    /// Video descriptor used in the M4 `wfd_video_formats` value. Keeps the
    /// two leading zero tokens Fire TV accepts, then the selected codec's
    /// static parameters.
    pub fn m4_video_descriptor(&self) -> String {
        format!(
            "00 00 {:02X} {:02X} {:08X} {:08X} {:08X} {:02X} {:04X} 0000 {:02X} none none",
            0x01u32, // constrained baseline
            self.video.level,
            self.mode.bit(),
            0u32, // VESA
            0u32, // HH
            self.video.latency,
            self.video.min_slice_size,
            0u32, // frame rate control disabled
        )
    }

    pub fn m4_audio_descriptor(&self) -> String {
        match &self.audio {
            Some(_) => "AAC 00000001 00".to_string(),
            None => "none".to_string(),
        }
    }

    /// Body of the M4 `SET_PARAMETER` request. `presentation_uri` is the
    /// RTSP URL the sink should use (e.g. rtsp://192.168.49.1:7236/wfd1.0/streamid=0).
    pub fn m4_body(&self, presentation_uri: &str) -> String {
        format!(
            "wfd_video_formats: {}\r\nwfd_audio_codecs: {}\r\nwfd_presentation_URL: {} none\r\nwfd_client_rtp_ports: RTP/AVP/UDP;unicast {} {} mode=play\r\n",
            self.m4_video_descriptor(),
            self.m4_audio_descriptor(),
            presentation_uri,
            self.rtp_port0,
            self.rtp_port1,
        )
    }
}

/// M3 `GET_PARAMETER` query body used by GNOME Network Displays.
pub fn m3_query_body() -> String {
    const PARAMS: &[&str] = &[
        "wfd_client_rtp_ports",
        "wfd_audio_codecs",
        "wfd_video_formats",
        "wfd_display_edid",
        "wfd_idr_request_capability",
        "microsoft_cursor",
    ];
    let mut body = PARAMS.join("\r\n");
    body.push_str("\r\n");
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINK_BODY: &str = "wfd_client_rtp_ports: RTP/AVP/UDP;unicast 40000 40001 mode=play\r\n\
wfd_video_formats: 28 00 01 02 000000C0 00000000 00000000 00 0000 0000 00 none none, 01 02 00000081 00000000 00000000 00 0000 0000 00 none none\r\n\
wfd_audio_codecs: AAC 00000003 00, LPCM 0000000F 00\r\n\
wfd_idr_request_capability: 1\r\n";

    #[test]
    fn parses_realistic_sink_response() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        assert!(p.has_rtp_ports);
        assert_eq!(p.rtp_port0, 40000);
        assert_eq!(p.rtp_port1, 40001);
        assert_eq!(p.video_codecs.len(), 2);
        assert!(p.video_codecs[0].supports_mode(Mode::R720p60));
        assert!(p.video_codecs[0].supports_mode(Mode::R1080p30));
        assert!(!p.video_codecs[0].supports_mode(Mode::R1080p60));
        assert!(p.video_codecs[1].supports_mode(Mode::R480p60));
        assert!(p.idr_request_capability);
        assert_eq!(p.supported_modes(), vec![Mode::R480p60, Mode::R720p60, Mode::R1080p30]);
    }

    #[test]
    fn selects_video_and_aac() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let sel = p.select(Mode::R720p60, true).unwrap();
        assert_eq!(sel.mode, Mode::R720p60);
        assert_eq!(sel.video.level, 0x02);
        assert_eq!(sel.rtp_port0, 40000);
        assert_eq!(sel.rtp_port1, 40001);
        assert_eq!(sel.audio.unwrap().kind, "AAC");
    }

    #[test]
    fn rejects_unsupported_mode_with_helpful_list() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let err = p.select(Mode::R1080p60, true).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("1920x1080p60"), "{msg}");
        assert!(msg.contains("1280x720p60"), "{msg}");
    }

    #[test]
    fn selects_without_audio_when_disabled() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let sel = p.select(Mode::R720p60, false).unwrap();
        assert!(sel.audio.is_none());
        assert_eq!(sel.m4_audio_descriptor(), "none");
    }

    #[test]
    fn builds_m4_body_with_fire_tv_compatible_video_descriptor() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let sel = p.select(Mode::R720p60, true).unwrap();
        assert_eq!(
            sel.m4_video_descriptor(),
            "00 00 01 02 00000040 00000000 00000000 00 0000 0000 00 none none"
        );
        let body = sel.m4_body("rtsp://192.168.49.2:7236/wfd1.0/streamid=0");
        assert_eq!(
            body,
            "wfd_video_formats: 00 00 01 02 00000040 00000000 00000000 00 0000 0000 00 none none\r\n\
wfd_audio_codecs: AAC 00000001 00\r\n\
wfd_presentation_URL: rtsp://192.168.49.2:7236/wfd1.0/streamid=0 none\r\n\
wfd_client_rtp_ports: RTP/AVP/UDP;unicast 40000 40001 mode=play\r\n"
        );
    }

    #[test]
    fn supports_semicolon_rtp_ports_and_equals_separator() {
        let body = "wfd_client_rtp_ports=RTP/AVP/UDP;unicast;rtp-port0=50000;rtp-port1=0\n\
wfd_video_formats=01 01 00000081 00000000 00000000 00 0000 0000 00 none none\n\
wfd_audio_codecs=AAC 00000001 00\n";
        // Note: simple "=" form lacks the native/preferred prefix; reject.
        assert!(SinkParams::parse(body).is_err());

        let body = "wfd_client_rtp_ports: RTP/AVP/UDP;unicast;rtp-port0=50000;rtp-port1=0\n\
wfd_video_formats: 00 00 01 01 00000081 00000000 00000000 00 0000 0000 00 none none\n\
wfd_audio_codecs: AAC 00000001 00\n";
        let p = SinkParams::parse(body).unwrap();
        assert_eq!(p.rtp_port0, 50000);
        assert_eq!(p.rtp_port1, 0);
        assert!(p.video_codecs[0].supports_mode(Mode::R480p60));
    }

    #[test]
    fn rejects_secondary_only_sink() {
        let body = SINK_BODY.replace("unicast 40000 40001", "unicast 0 40001");
        let p = SinkParams::parse(&body).unwrap();
        assert_eq!(p.select(Mode::R720p60, true).unwrap_err(), ParamsError::SecondarySinkOnly);
    }

    #[test]
    fn rejects_missing_parts() {
        assert_eq!(SinkParams::parse("wfd_video_formats: none").unwrap_err(), ParamsError::MissingRtpPorts);
        let no_video = "wfd_client_rtp_ports: RTP/AVP/UDP;unicast 40000 0 mode=play\n";
        assert_eq!(SinkParams::parse(no_video).unwrap_err(), ParamsError::MissingVideoFormats);
    }

    #[test]
    fn audio_requires_aac() {
        let body = SINK_BODY.replace("AAC 00000003 00, LPCM 0000000F 00", "LPCM 0000000F 00");
        let p = SinkParams::parse(&body).unwrap();
        assert_eq!(p.select(Mode::R720p60, true).unwrap_err(), ParamsError::NoAacAudio);
        assert!(p.select(Mode::R720p60, false).is_ok());
    }
}
