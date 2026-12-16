//! Popup selection dialog implemented with the system `zenity` (GTK).
//!
//! Two uses:
//! * choose the Fire TV when more than one Wi-Fi Display sink is discovered;
//! * choose the stream resolution from the modes the connected TV actually
//!   advertised in its WFD M3 capability response. The mode matching the
//!   current PC screen resolution is placed at the top and marked
//!   "(recommended)".

use tokio::process::Command;
use tracing::debug;

use crate::nm::Peer;
use crate::wfd::params::Mode;

const PREFERRED_MODES: [Mode; 5] = [
    Mode::P1080_60,
    Mode::P1080_30,
    Mode::P720_60,
    Mode::P720_30,
    Mode::P480_60,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickOutcome {
    Selected {
        sink_index: Option<usize>,
        mode: Option<Mode>,
    },
    Cancelled,
    Unavailable(String),
}

/// Inputs for one popup invocation.
pub struct PickerRequest<'a> {
    pub peers: &'a [Peer],
    /// Show a Fire TV combo listing `peers`.
    pub select_sink: bool,
    /// `Some(modes)` shows a Resolution combo containing exactly these
    /// TV-supported modes (in display order). `None` omits the combo.
    pub modes: Option<&'a [Mode]>,
    /// Mode to mark "(recommended)" and prefer when parsing/displaying.
    pub recommended: Option<Mode>,
    /// Name used in the popup text when only choosing a resolution.
    pub target_name: Option<&'a str>,
    /// Current PC screen resolution (width, height), shown in the popup text.
    pub screen_size: Option<(u32, u32)>,
}

fn sanitize_field(s: &str) -> String {
    s.replace(['\n', '\r', '|'], " ").trim().to_string()
}

pub fn peer_label(peer: &Peer) -> String {
    let name = sanitize_field(&peer.name);
    let name = if name.is_empty() { "Unknown TV".to_string() } else { name };
    format!("{} ({})", name, sanitize_field(&peer.hw_address))
}

pub fn mode_label(mode: Mode) -> String {
    format!(
        "{} ({} Mbit/s)",
        mode.label(),
        mode.default_bitrate_kbps() / 1000
    )
}

fn label_for(mode: Mode, recommended: Option<Mode>) -> String {
    let base = mode_label(mode);
    if recommended == Some(mode) {
        format!("{base} (recommended)")
    } else {
        base
    }
}

fn pixel_rate(mode: Mode) -> u64 {
    mode.width as u64 * mode.height as u64 * mode.fps as u64
}

/// Choose the recommended mode among the TV-supported modes for the current
/// PC screen resolution:
/// * exact match on width/height (highest refresh rate) if the TV supports it;
/// * otherwise the highest-resolution supported mode (then highest fps);
/// * without screen info, the best common mode (1080p60 first).
pub fn recommended_for(supported: &[Mode], screen_size: Option<(u32, u32)>) -> Option<Mode> {
    if supported.is_empty() {
        return None;
    }
    if let Some((sw, sh)) = screen_size {
        let mut exact: Vec<Mode> = supported
            .iter()
            .copied()
            .filter(|m| m.width == sw && m.height == sh)
            .collect();
        if !exact.is_empty() {
            exact.sort_by_key(|m| m.fps);
            return exact.last().copied();
        }
        return supported.iter().copied().max_by_key(|m| {
            (
                m.width as u64 * m.height as u64,
                m.fps,
                m.width as u64,
            )
        });
    }
    default_for(supported)
}

/// Order the modes the TV actually advertised. The recommended mode (if
/// supported) is first, then the common modes in preference order, then the
/// remaining supported modes from highest pixel rate to lowest. Unsupported
/// modes are never included.
pub fn modes_for_tv(supported: &[Mode], recommended: Option<Mode>) -> Vec<Mode> {
    let mut out: Vec<Mode> = Vec::new();
    if let Some(rec) = recommended {
        if supported.contains(&rec) {
            out.push(rec);
        }
    }
    for m in PREFERRED_MODES {
        if supported.contains(&m) && !out.contains(&m) {
            out.push(m);
        }
    }
    let mut rest: Vec<Mode> = supported
        .iter()
        .copied()
        .filter(|m| !out.contains(m))
        .collect();
    rest.sort_by(|a, b| {
        pixel_rate(*b)
            .cmp(&pixel_rate(*a))
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.fps.cmp(&a.fps))
            .then_with(|| a.label().cmp(&b.label()))
    });
    out.extend(rest);
    out
}

/// Best default mode among the TV-supported modes without screen info
/// (prefers 1080p60, then 1080p30, 720p60, 720p30, 480p60, then the highest
/// pixel rate).
pub fn default_for(supported: &[Mode]) -> Option<Mode> {
    PREFERRED_MODES
        .into_iter()
        .find(|m| supported.contains(m))
        .or_else(|| {
            supported
                .iter()
                .copied()
                .max_by_key(|m| (pixel_rate(*m), m.width))
        })
}

/// Build the zenity command line. Kept separate for unit tests.
pub fn build_args(req: &PickerRequest<'_>) -> Vec<String> {
    let select_mode = req.modes.is_some_and(|m| !m.is_empty());
    let mut args: Vec<String> = vec![
        "--forms".into(),
        "--title=Screenshare".into(),
        "--modal".into(),
        "--ok-label=Start casting".into(),
        "--cancel-label=Cancel".into(),
        "--separator=\n".into(),
    ];
    let screen_note = req
        .screen_size
        .map(|(w, h)| format!(" (PC screen: {w}x{h})"))
        .unwrap_or_default();
    let text = match (req.select_sink, select_mode) {
        (true, true) => format!(
            "Multiple Wi-Fi Display sinks found. Choose the Fire TV and resolution{screen_note}:"
        ),
        (true, false) => "Multiple Wi-Fi Display sinks found. Choose the Fire TV:".to_string(),
        (false, true) => match req.target_name {
            Some(name) if !name.trim().is_empty() => format!(
                "Choose the stream resolution for {}{}:",
                sanitize_field(name),
                screen_note
            ),
            _ => format!("Choose the stream resolution{screen_note}:"),
        },
        (false, false) => String::new(),
    };
    args.push(format!("--text={text}"));
    if req.select_sink {
        let values = req
            .peers
            .iter()
            .map(peer_label)
            .collect::<Vec<_>>()
            .join("|");
        args.push("--add-combo=Fire TV".into());
        args.push(format!("--combo-values={values}"));
    }
    if select_mode {
        let values = req
            .modes
            .unwrap_or(&[])
            .iter()
            .map(|m| label_for(*m, req.recommended))
            .collect::<Vec<_>>()
            .join("|");
        args.push("--add-combo=Resolution".into());
        args.push(format!("--combo-values={values}"));
    }
    args
}

/// Parse zenity output. Expected lines are the selected combo labels in the
/// same order as the combos. The recommended mode's label carries the
/// "(recommended)" suffix.
pub fn parse_output(stdout: &str, req: &PickerRequest<'_>) -> Option<PickOutcome> {
    let select_mode = req.modes.is_some_and(|m| !m.is_empty());
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut idx = 0usize;
    let sink_index = if req.select_sink {
        let line = lines.get(idx)?;
        idx += 1;
        let peer_labels: Vec<String> = req.peers.iter().map(peer_label).collect();
        Some(peer_labels.iter().position(|l| l == line)?)
    } else {
        None
    };
    let mode = if select_mode {
        let line = lines.get(idx)?;
        let mode_list = req.modes.unwrap_or(&[]);
        let pos = mode_list
            .iter()
            .position(|m| label_for(*m, req.recommended) == *line)?;
        Some(mode_list[pos])
    } else {
        None
    };
    Some(PickOutcome::Selected { sink_index, mode })
}

/// Show the popup and wait for the user's choice. A cancelled dialog returns
/// [`PickOutcome::Cancelled`]; a missing/broken zenity returns
/// [`PickOutcome::Unavailable`].
pub async fn pick(req: &PickerRequest<'_>) -> PickOutcome {
    let args = build_args(req);
    debug!(?args, "opening zenity picker");
    let output = match Command::new("zenity")
        .args(&args)
        .kill_on_drop(true)
        .output()
        .await
    {
        Ok(o) => o,
        Err(e) => return PickOutcome::Unavailable(format!("could not run zenity: {e}")),
    };
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        match parse_output(&stdout, req) {
            Some(outcome) => outcome,
            // A successful exit without parsable output should not happen,
            // but treat it as unavailable rather than guessing.
            None => PickOutcome::Unavailable(format!(
                "could not parse picker output {:?}",
                stdout.trim()
            )),
        }
    } else if output.status.code() == Some(1) {
        PickOutcome::Cancelled
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        PickOutcome::Unavailable(format!(
            "zenity exited with {} ({})",
            output.status,
            stderr.trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::OwnedObjectPath;

    fn peer(name: &str, mac: &str) -> Peer {
        let path_id: String = mac.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        Peer {
            path: OwnedObjectPath::try_from(format!("/org/freedesktop/NetworkManager/WifiP2PPeer/{path_id}")).unwrap(),
            name: name.to_string(),
            hw_address: mac.to_string(),
            wfd_ies: Vec::new(),
            device_info: None,
            strength: None,
        }
    }

    fn resolve_request<'a>(
        peers: &'a [Peer],
        modes: &'a [Mode],
        recommended: Option<Mode>,
        screen_size: Option<(u32, u32)>,
    ) -> PickerRequest<'a> {
        PickerRequest {
            peers,
            select_sink: false,
            modes: Some(modes),
            recommended,
            target_name: Some("Salotto"),
            screen_size,
        }
    }

    #[test]
    fn labels_are_clean() {
        let p = peer("Fire TV | Amos\n", "2A:7B:11:05:FC:74");
        assert_eq!(peer_label(&p), "Fire TV   Amos (2A:7B:11:05:FC:74)");
        assert_eq!(mode_label(Mode::P1080_60), "1920x1080p60 (16 Mbit/s)");
        assert_eq!(
            label_for(Mode::P1080_60, Some(Mode::P1080_60)),
            "1920x1080p60 (16 Mbit/s) (recommended)"
        );
        assert_eq!(label_for(Mode::P1080_60, None), "1920x1080p60 (16 Mbit/s)");
    }

    #[test]
    fn recommended_matches_screen_resolution_when_supported() {
        let supported = vec![
            Mode::P1080_30,
            Mode::P1080_60,
            Mode::P720_60,
            Mode::from_cli("800x600p60").unwrap(),
        ];
        // Exact resolution match picks the highest refresh rate.
        assert_eq!(
            recommended_for(&supported, Some((1920, 1080))),
            Some(Mode::P1080_60)
        );
        assert_eq!(
            recommended_for(&supported, Some((800, 600))),
            Some(Mode::from_cli("800x600p60").unwrap())
        );
        // Non-exact screen: highest supported resolution then fps.
        assert_eq!(
            recommended_for(&supported, Some((2560, 1600))),
            Some(Mode::P1080_60)
        );
        // No screen info: best common mode.
        assert_eq!(recommended_for(&supported, None), Some(Mode::P1080_60));
        assert_eq!(recommended_for(&[], Some((1920, 1080))), None);
    }

    #[test]
    fn modes_for_tv_puts_recommended_first_and_only_tv_supported() {
        let supported = vec![
            Mode::from_cli("800x600p30").unwrap(),
            Mode::P720_60,
            Mode::P1080_30,
            Mode::from_cli("640x480p60").unwrap(),
        ];
        let rec = recommended_for(&supported, Some((2560, 1600)));
        assert_eq!(rec, Some(Mode::P1080_30));
        let ordered = modes_for_tv(&supported, rec);
        assert_eq!(ordered.len(), supported.len());
        assert_eq!(ordered[0], Mode::P1080_30); // recommended first
        assert_eq!(ordered[1], Mode::P720_60);
        assert!(!ordered.contains(&Mode::P1080_60));
        for m in &supported {
            assert!(ordered.contains(m));
        }
        // Without recommended first slot falls back to preferred order.
        let ordered_no_rec = modes_for_tv(&supported, None);
        assert_eq!(ordered_no_rec[0], Mode::P1080_30);
        assert_eq!(default_for(&[Mode::P480_60]), Some(Mode::P480_60));
        assert_eq!(default_for(&[]), None);
    }

    #[test]
    fn builds_args_for_sink_only_without_resolution() {
        let peers = vec![peer("Salotto", "AA:BB"), peer("Camera", "CC:DD")];
        let req = PickerRequest {
            peers: &peers,
            select_sink: true,
            modes: None,
            recommended: None,
            target_name: None,
            screen_size: None,
        };
        let args = build_args(&req);
        assert!(args.contains(&"--forms".to_string()));
        assert!(args.iter().any(|a| a == "--add-combo=Fire TV"));
        assert!(args.iter().all(|a| !a.contains("Resolution")));
        assert!(args.iter().all(|a| !a.contains("combo-values=1920x1080p60")));
    }

    #[test]
    fn builds_resolution_args_with_recommended_marker() {
        let peers = vec![peer("Salotto", "AA:BB")];
        let modes = vec![Mode::P1080_30, Mode::P720_60];
        let req = resolve_request(&peers, &modes, Some(Mode::P1080_30), Some((2560, 1600)));
        let args = build_args(&req);
        assert!(args.iter().all(|a| a != "--add-combo=Fire TV"));
        assert!(args.iter().any(|a| a == "--add-combo=Resolution"));
        let values = args
            .iter()
            .find(|a| a.starts_with("--combo-values="))
            .unwrap();
        assert_eq!(
            values,
            "--combo-values=1920x1080p30 (10 Mbit/s) (recommended)|1280x720p60 (7 Mbit/s)"
        );
        let text = args.iter().find(|a| a.starts_with("--text=")).unwrap();
        assert!(text.contains("PC screen: 2560x1600"), "{text}");
    }

    #[test]
    fn parses_resolution_selection_marked_and_unmarked() {
        let peers = vec![peer("Salotto", "AA:BB")];
        let modes = vec![Mode::P1080_60, Mode::P1080_30, Mode::P720_60];
        let req = resolve_request(&peers, &modes, Some(Mode::P1080_60), None);
        // Recommended mode label includes the suffix.
        let picked = parse_output("1920x1080p60 (16 Mbit/s) (recommended)\n", &req).unwrap();
        assert_eq!(
            picked,
            PickOutcome::Selected {
                sink_index: None,
                mode: Some(Mode::P1080_60),
            }
        );
        // Non-recommended labels do not include the suffix.
        let picked = parse_output("1920x1080p30 (10 Mbit/s)\n", &req).unwrap();
        assert_eq!(
            picked,
            PickOutcome::Selected {
                sink_index: None,
                mode: Some(Mode::P1080_30),
            }
        );
        // Missing suffix on the recommended entry or suffix on another entry is rejected.
        assert!(parse_output("1920x1080p60 (16 Mbit/s)\n", &req).is_none());
        assert!(parse_output("1920x1080p30 (10 Mbit/s) (recommended)\n", &req).is_none());
    }

    #[test]
    fn parses_sink_selection_and_rejects_unknown() {
        let peers = vec![peer("Salotto", "AA:BB"), peer("Camera", "CC:DD")];
        let req = PickerRequest {
            peers: &peers,
            select_sink: true,
            modes: None,
            recommended: None,
            target_name: None,
            screen_size: None,
        };
        let picked = parse_output("Camera (CC:DD)\n", &req).unwrap();
        assert_eq!(
            picked,
            PickOutcome::Selected {
                sink_index: Some(1),
                mode: None,
            }
        );
        assert!(parse_output("Nonexistent (XX:YY)\n", &req).is_none());
        let modes = [Mode::P1080_60];
        let res_req = resolve_request(&peers, &modes, Some(Mode::P1080_60), None);
        assert!(parse_output("", &res_req).is_none());
    }
}
