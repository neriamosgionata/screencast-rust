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
    #[error("sink does not support requested mode {0}; supported modes: {1}")]
    ModeUnsupported(Mode, String),
}

/// WFD resolution table selection (Table 34/35/36 in the WFD spec).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModeTable {
    Cea,
    Vesa,
    Hh,
}

/// A Wi-Fi Display video mode: one bit in one of the CEA / VESA / HH
/// resolution bitmaps advertised by the sink in its M3 capability response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode {
    pub table: ModeTable,
    pub index: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub interlaced: bool,
}

// CEA modes (WFD spec Table 34 plus the 4K entries 17..26 used by R2 sinks;
// Fire TV advertises all bits of its CEA mask). Entries 2, 4, 9 and 14 are
// interlaced; the media pipeline only produces progressive video, so the
// picker and negotiation filters exclude them.
const CEA_MODES: [(u32, u32, u32, bool); 27] = [
    (640, 480, 60, false),    // 0
    (720, 480, 60, false),    // 1
    (720, 480, 60, true),     // 2 interlaced
    (720, 576, 50, false),    // 3
    (720, 576, 50, true),     // 4 interlaced
    (1280, 720, 30, false),   // 5
    (1280, 720, 60, false),   // 6
    (1920, 1080, 30, false),  // 7
    (1920, 1080, 60, false),  // 8
    (1920, 1080, 60, true),   // 9 interlaced
    (1280, 720, 25, false),   // 10
    (1280, 720, 50, false),   // 11
    (1920, 1080, 25, false),  // 12
    (1920, 1080, 50, false),  // 13
    (1920, 1080, 50, true),   // 14 interlaced
    (1280, 720, 24, false),   // 15
    (1920, 1080, 24, false),  // 16
    (3840, 2160, 24, false),  // 17
    (3840, 2160, 25, false),  // 18
    (3840, 2160, 30, false),  // 19
    (3840, 2160, 50, false),  // 20
    (3840, 2160, 60, false),  // 21
    (4096, 2160, 24, false),  // 22
    (4096, 2160, 25, false),  // 23
    (4096, 2160, 30, false),  // 24
    (4096, 2160, 50, false),  // 25
    (4096, 2160, 60, false),  // 26
];

// VESA modes: WFD Table 35 entries 0..28 (index 25 is 1680x1024p60 per the
// specification), plus the higher VESA entries at bits 29..31 (2560x1440 /
// 2560x1600) which some sinks/GND advertise in the same bitmap. Bit 32+
// cannot be represented in the 32-bit VESA-Support field of M4.
const VESA_MODES: [(u32, u32, u32, bool); 32] = [
    (800, 600, 30, false),    // 0
    (800, 600, 60, false),    // 1
    (1024, 768, 30, false),   // 2
    (1024, 768, 60, false),   // 3
    (1152, 864, 30, false),   // 4
    (1152, 864, 60, false),   // 5
    (1280, 768, 30, false),   // 6
    (1280, 768, 60, false),   // 7
    (1280, 800, 30, false),   // 8
    (1280, 800, 60, false),   // 9
    (1360, 768, 30, false),   // 10
    (1360, 768, 60, false),   // 11
    (1366, 768, 30, false),   // 12
    (1366, 768, 60, false),   // 13
    (1280, 1024, 30, false),  // 14
    (1280, 1024, 60, false),  // 15
    (1400, 1050, 30, false),  // 16
    (1400, 1050, 60, false),  // 17
    (1440, 900, 30, false),   // 18
    (1440, 900, 60, false),   // 19
    (1600, 900, 30, false),   // 20
    (1600, 900, 60, false),   // 21
    (1600, 1200, 30, false),  // 22
    (1600, 1200, 60, false),  // 23
    (1680, 1024, 30, false),  // 24
    (1680, 1024, 60, false),  // 25
    (1680, 1050, 30, false),  // 26
    (1680, 1050, 60, false),  // 27
    (1920, 1200, 30, false),  // 28
    (2560, 1440, 30, false),  // 29
    (2560, 1440, 60, false),  // 30
    (2560, 1600, 30, false),  // 31
];

// HH (handheld) modes, WFD Table 36.
const HH_MODES: [(u32, u32, u32, bool); 12] = [
    (800, 480, 30, false),   // 0
    (800, 480, 60, false),   // 1
    (854, 480, 30, false),   // 2
    (854, 480, 60, false),   // 3
    (864, 480, 30, false),   // 4
    (864, 480, 60, false),   // 5
    (640, 360, 30, false),   // 6
    (640, 360, 60, false),   // 7
    (960, 540, 30, false),   // 8
    (960, 540, 60, false),   // 9
    (848, 480, 30, false),   // 10
    (848, 480, 60, false),   // 11
];

fn table_modes(table: ModeTable, defs: &[(u32, u32, u32, bool)]) -> Vec<Mode> {
    defs.iter()
        .enumerate()
        .map(|(i, &(width, height, fps, interlaced))| Mode {
            table,
            index: i as u8,
            width,
            height,
            fps,
            interlaced,
        })
        .collect()
}

impl Mode {
    // Common mode constants used by the pipeline, tests and fallbacks.
    pub const P480_60: Mode = Mode { table: ModeTable::Cea, index: 0, width: 640, height: 480, fps: 60, interlaced: false };
    pub const P720_30: Mode = Mode { table: ModeTable::Cea, index: 5, width: 1280, height: 720, fps: 30, interlaced: false };
    pub const P720_60: Mode = Mode { table: ModeTable::Cea, index: 6, width: 1280, height: 720, fps: 60, interlaced: false };
    pub const P1080_30: Mode = Mode { table: ModeTable::Cea, index: 7, width: 1920, height: 1080, fps: 30, interlaced: false };
    pub const P1080_60: Mode = Mode { table: ModeTable::Cea, index: 8, width: 1920, height: 1080, fps: 60, interlaced: false };

    /// All table entries, including interlaced ones.
    pub fn all_modes() -> Vec<Mode> {
        let mut out = Vec::with_capacity(CEA_MODES.len() + VESA_MODES.len() + HH_MODES.len());
        out.extend(table_modes(ModeTable::Cea, &CEA_MODES));
        out.extend(table_modes(ModeTable::Vesa, &VESA_MODES));
        out.extend(table_modes(ModeTable::Hh, &HH_MODES));
        out
    }

    /// All progressive modes (what the media pipeline can encode).
    pub fn all_progressive() -> Vec<Mode> {
        Self::all_modes().into_iter().filter(|m| !m.interlaced).collect()
    }

    /// Bit value in the selected CEA/VESA/HH support bitmap.
    pub fn table_bit(self) -> u32 {
        1u32.checked_shl(self.index as u32).unwrap_or(0)
    }

    pub fn width(self) -> u32 {
        self.width
    }
    pub fn height(self) -> u32 {
        self.height
    }
    pub fn fps(self) -> u32 {
        self.fps
    }
    pub fn label(self) -> String {
        if self.interlaced {
            format!("{}x{}i{}", self.width, self.height, self.fps)
        } else {
            format!("{}x{}p{}", self.width, self.height, self.fps)
        }
    }

    /// Default video bitrate in kbit/s for a mode. The five common modes
    /// keep their tuned values; every other mode uses a bits-per-pixel
    /// heuristic capped at 20 Mbit/s for the Wi-Fi Direct link.
    pub fn default_bitrate_kbps(self) -> u32 {
        match (self.width, self.height, self.fps) {
            (640, 480, 60) => 2000,
            (1280, 720, 30) => 4000,
            (1280, 720, 60) => 7000,
            (1920, 1080, 30) => 10000,
            (1920, 1080, 60) => 16000,
            _ => {
                let px_per_sec = self.width as f64 * self.height as f64 * self.fps as f64;
                let kbps = (px_per_sec * 0.13 / 1000.0 / 500.0).round() * 500.0;
                (kbps as u32).clamp(1500, 20000)
            }
        }
    }

    fn alias(value: &str) -> Option<Mode> {
        let mode = |table, index| {
            Self::all_modes()
                .into_iter()
                .find(|m| m.table == table && m.index == index)
        };
        match value {
            "480p" | "480p60" | "640x480" => Some(Self::P480_60),
            "720p" | "720p60" => Some(Self::P720_60),
            "720p30" => Some(Self::P720_30),
            "1080p" | "1080p60" => Some(Self::P1080_60),
            "1080p30" => Some(Self::P1080_30),
            "4k" | "4k60" | "2160p60" => mode(ModeTable::Cea, 21),
            "4k30" | "2160p30" => mode(ModeTable::Cea, 19),
            "4k24" | "2160p24" => mode(ModeTable::Cea, 17),
            "4k25" | "2160p25" => mode(ModeTable::Cea, 18),
            "4k50" | "2160p50" => mode(ModeTable::Cea, 20),
            "1440p" | "1440p60" => mode(ModeTable::Vesa, 30),
            "1440p30" => mode(ModeTable::Vesa, 29),
            "1600p30" => mode(ModeTable::Vesa, 31),
            _ => None,
        }
    }

    /// Parse CLI mode names: exact labels like "1920x1080p60" or aliases
    /// such as "1080p60", "4k30", "1440p60".
    pub fn from_cli(value: &str) -> Option<Mode> {
        let v = value.trim().to_ascii_lowercase();
        if let Some(m) = Self::alias(&v) {
            return Some(m);
        }
        let modes = Self::all_progressive();
        if let Some(m) = modes.iter().find(|m| m.label().eq_ignore_ascii_case(&v)) {
            return Some(*m);
        }
        // "WxH" without refresh rate: pick the highest refresh rate available.
        if let Some((w, h)) = v.split_once('x') {
            let w: u32 = w.parse().ok()?;
            let h: u32 = h.parse().ok()?;
            let mut matches: Vec<Mode> = modes
                .into_iter()
                .filter(|m| m.width == w && m.height == h)
                .collect();
            matches.sort_by_key(|m| m.fps);
            return matches.last().copied();
        }
        None
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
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
        let bitmap = match mode.table {
            ModeTable::Cea => self.cea_sup,
            ModeTable::Vesa => self.vesa_sup,
            ModeTable::Hh => self.hh_sup,
        };
        self.supports_constrained_baseline() && (bitmap & mode.table_bit()) != 0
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
    /// Raw `wfd_video_formats` value from the last M3 response (used to cache
    /// TV capabilities across runs).
    pub raw_video_formats: String,
    /// Raw `wfd_audio_codecs` value from the last M3 response.
    pub raw_audio_codecs: String,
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
                    params.raw_video_formats = value.to_string();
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
                    params.raw_audio_codecs = value.to_string();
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

    /// Rebuild capability parameters from cached raw M3 video/audio values.
    /// RTP ports in the returned value are placeholders; callers use this
    /// only to list/select supported modes before a live connection.
    pub fn from_raw_capabilities(
        video_formats: &str,
        audio_codecs: &str,
        idr_request_capability: bool,
    ) -> Result<Self, ParamsError> {
        let body = format!(
            "wfd_client_rtp_ports: RTP/AVP/UDP;unicast 1 0 mode=play\r\n\
wfd_video_formats: {video_formats}\r\n\
wfd_audio_codecs: {audio_codecs}\r\n\
wfd_idr_request_capability: {}\r\n",
            if idr_request_capability { 1 } else { 0 }
        );
        Self::parse(&body)
    }

    /// Nested-list of supported progressive modes across all CBP-capable codecs.
    pub fn supported_modes(&self) -> Vec<Mode> {
        let mut out = Vec::new();
        for mode in Mode::all_progressive() {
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
        let bit = self.mode.table_bit();
        let (cea, vesa, hh) = match self.mode.table {
            ModeTable::Cea => (bit, 0u32, 0u32),
            ModeTable::Vesa => (0u32, bit, 0u32),
            ModeTable::Hh => (0u32, 0u32, bit),
        };
        format!(
            "00 00 {:02X} {:02X} {:08X} {:08X} {:08X} {:02X} {:04X} 0000 {:02X} none none",
            0x01u32, // constrained baseline
            self.video.level,
            cea,
            vesa,
            hh,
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
        assert!(p.video_codecs[0].supports_mode(Mode::P720_60));
        assert!(p.video_codecs[0].supports_mode(Mode::P1080_30));
        assert!(!p.video_codecs[0].supports_mode(Mode::P1080_60));
        assert!(p.video_codecs[1].supports_mode(Mode::P480_60));
        assert!(p.idr_request_capability);
        assert_eq!(p.supported_modes(), vec![Mode::P480_60, Mode::P720_60, Mode::P1080_30]);
    }

    #[test]
    fn selects_video_and_aac() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let sel = p.select(Mode::P720_60, true).unwrap();
        assert_eq!(sel.mode, Mode::P720_60);
        assert_eq!(sel.video.level, 0x02);
        assert_eq!(sel.rtp_port0, 40000);
        assert_eq!(sel.rtp_port1, 40001);
        assert_eq!(sel.audio.unwrap().kind, "AAC");
    }

    #[test]
    fn rejects_unsupported_mode_with_helpful_list() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let err = p.select(Mode::P1080_60, true).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("1920x1080p60"), "{msg}");
        assert!(msg.contains("1280x720p60"), "{msg}");
    }

    #[test]
    fn selects_without_audio_when_disabled() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let sel = p.select(Mode::P720_60, false).unwrap();
        assert!(sel.audio.is_none());
        assert_eq!(sel.m4_audio_descriptor(), "none");
    }

    #[test]
    fn builds_m4_body_with_fire_tv_compatible_video_descriptor() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let sel = p.select(Mode::P720_60, true).unwrap();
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
        assert!(p.video_codecs[0].supports_mode(Mode::P480_60));
    }

    #[test]
    fn rejects_secondary_only_sink() {
        let body = SINK_BODY.replace("unicast 40000 40001", "unicast 0 40001");
        let p = SinkParams::parse(&body).unwrap();
        assert_eq!(p.select(Mode::P720_60, true).unwrap_err(), ParamsError::SecondarySinkOnly);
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
        assert_eq!(p.select(Mode::P720_60, true).unwrap_err(), ParamsError::NoAacAudio);
        assert!(p.select(Mode::P720_60, false).is_ok());
    }
    #[test]
    fn mode_tables_cover_all_progressive_standard_modes() {
        let modes = Mode::all_progressive();
        assert_eq!(Mode::all_modes().len(), 27 + 32 + 12);
        assert_eq!(modes.len(), 67);
        assert!(modes.iter().all(|m| !m.interlaced));
        assert!(modes.iter().all(|m| m.index < 32));
        let l = |s: &str| Mode::from_cli(s).unwrap();
        assert_eq!(l("1080p60"), Mode::P1080_60);
        assert_eq!(l("1920x1080p60"), Mode::P1080_60);
        assert_eq!(l("4k30"), l("3840x2160p30"));
        assert_eq!(l("4k60").index, 21);
        assert_eq!(l("2560x1440p60").table, ModeTable::Vesa);
        assert_eq!(l("2560x1600p30").index, 31);
        assert_eq!(l("800x480p30").table, ModeTable::Hh);
        assert_eq!(l("1920x1080"), Mode::P1080_60);
        assert!(Mode::from_cli("bogus").is_none());
        // Interlaced entries exist in the raw table but are not offered/parsed.
        assert_eq!(Mode::all_modes().iter().filter(|m| m.interlaced).count(), 4);
        assert!(Mode::from_cli("1920x1080i60").is_none());
    }

    #[test]
    fn m4_descriptor_places_bits_in_the_right_table() {
        let all_codec = VideoCodec {
            profile: 0x01,
            level: 0x01,
            cea_sup: u32::MAX,
            vesa_sup: u32::MAX,
            hh_sup: u32::MAX,
            latency: 0,
            min_slice_size: 0,
            max_slice_num: 1,
            max_slice_size_ratio: 0,
            frame_skipping_allowed: false,
        };
        let sink = SinkParams {
            rtp_port0: 40000,
            rtp_port1: 0,
            video_codecs: vec![all_codec],
            audio_codecs: vec![],
            idr_request_capability: false,
            has_rtp_ports: true,
            ..Default::default()
        };
        let desc_for = |name: &str| {
            let mode = Mode::from_cli(name).unwrap();
            sink.select(mode, false).unwrap().m4_video_descriptor()
        };
        assert_eq!(
            desc_for("1080p60"),
            "00 00 01 01 00000100 00000000 00000000 00 0000 0000 00 none none"
        );
        assert_eq!(
            desc_for("4k30"),
            "00 00 01 01 00080000 00000000 00000000 00 0000 0000 00 none none"
        );
        assert_eq!(
            desc_for("2560x1440p60"),
            "00 00 01 01 00000000 40000000 00000000 00 0000 0000 00 none none"
        );
        assert_eq!(
            desc_for("800x480p30"),
            "00 00 01 01 00000000 00000000 00000001 00 0000 0000 00 none none"
        );
        let modes = sink.supported_modes();
        assert_eq!(modes.len(), 67);
        let b = |name: &str| sink.select(Mode::from_cli(name).unwrap(), false).unwrap().mode.default_bitrate_kbps();
        assert_eq!(b("1080p60"), 16000);
        assert_eq!(b("1080p30"), 10000);
        assert_eq!(b("720p60"), 7000);
        assert_eq!(b("4k60"), 20000);
        assert_eq!(b("2560x1600p30"), 16000);
        assert!(Mode::from_cli("640x360p30").unwrap().default_bitrate_kbps() >= 1500);
    }

    #[test]
    fn raw_capabilities_round_trip() {
        let p = SinkParams::parse(SINK_BODY).unwrap();
        let cached = SinkParams::from_raw_capabilities(
            &p.raw_video_formats,
            &p.raw_audio_codecs,
            p.idr_request_capability,
        )
        .unwrap();
        assert_eq!(cached.supported_modes(), p.supported_modes());
        assert_eq!(cached.raw_video_formats, p.raw_video_formats);
        assert_eq!(cached.raw_audio_codecs, p.raw_audio_codecs);
    }

}
