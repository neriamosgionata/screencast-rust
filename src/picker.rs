//! Popup selection dialog implemented with the system `zenity` (GTK).
//!
//! Two uses:
//! * choose the Fire TV when more than one Wi-Fi Display sink is discovered;
//! * choose the stream resolution from the modes the connected TV actually
//!   advertised in its WFD M3 capability response.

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

fn pixel_rate(mode: Mode) -> u64 {
    mode.width as u64 * mode.height as u64 * mode.fps as u64
}

/// Order the modes the TV actually advertised: the common modes first (if
/// supported), then the remaining supported modes from highest pixel rate to
/// lowest. Unsupported modes are never included.
pub fn modes_for_tv(supported: &[Mode]) -> Vec<Mode> {
    let mut out: Vec<Mode> = Vec::new();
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

/// Best default mode among the TV-supported modes (prefers 1080p60, then
/// 1080p30, 720p60, 720p30, 480p60, then the highest pixel rate).
pub fn default_for(supported: &[Mode]) -> Option<Mode> {
    modes_for_tv(supported).into_iter().next()
}

/// Build the zenity command line. Kept separate for unit tests.
/// `modes = Some(&[...])` adds a Resolution combo containing exactly those
/// (TV-supported) modes; `None` omits the resolution combo.
pub fn build_args(
    peers: &[Peer],
    select_sink: bool,
    modes: Option<&[Mode]>,
    target_name: Option<&str>,
) -> Vec<String> {
    let select_mode = modes.is_some_and(|m| !m.is_empty());
    let mut args: Vec<String> = vec![
        "--forms".into(),
        "--title=Screenshare".into(),
        "--modal".into(),
        "--ok-label=Start casting".into(),
        "--cancel-label=Cancel".into(),
        "--separator=\n".into(),
    ];
    let text = match (select_sink, select_mode) {
        (true, true) => "Multiple Wi-Fi Display sinks found. Choose the Fire TV and resolution:".to_string(),
        (true, false) => "Multiple Wi-Fi Display sinks found. Choose the Fire TV:".to_string(),
        (false, true) => match target_name {
            Some(name) if !name.trim().is_empty() => {
                format!("Choose the stream resolution for {}:", sanitize_field(name))
            }
            _ => "Choose the stream resolution:".to_string(),
        },
        (false, false) => String::new(),
    };
    args.push(format!("--text={text}"));
    if select_sink {
        let values = peers
            .iter()
            .map(peer_label)
            .collect::<Vec<_>>()
            .join("|");
        args.push("--add-combo=Fire TV".into());
        args.push(format!("--combo-values={values}"));
    }
    if select_mode {
        let values = modes
            .unwrap_or(&[])
            .iter()
            .map(|m| mode_label(*m))
            .collect::<Vec<_>>()
            .join("|");
        args.push("--add-combo=Resolution".into());
        args.push(format!("--combo-values={values}"));
    }
    args
}

/// Parse zenity output. Expected lines are the selected combo labels in the
/// same order as the combos.
pub fn parse_output(
    stdout: &str,
    peers: &[Peer],
    select_sink: bool,
    modes: Option<&[Mode]>,
) -> Option<PickOutcome> {
    let select_mode = modes.is_some_and(|m| !m.is_empty());
    let lines: Vec<&str> = stdout.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut idx = 0usize;
    let sink_index = if select_sink {
        let line = lines.get(idx)?;
        idx += 1;
        let peer_labels: Vec<String> = peers.iter().map(peer_label).collect();
        Some(peer_labels.iter().position(|l| l == line)?)
    } else {
        None
    };
    let mode = if select_mode {
        let line = lines.get(idx)?;
        let mode_list = modes.unwrap_or(&[]);
        let pos = mode_list.iter().position(|m| mode_label(*m) == *line)?;
        Some(mode_list[pos])
    } else {
        None
    };
    Some(PickOutcome::Selected { sink_index, mode })
}

/// Show the popup and wait for the user's choice. A cancelled dialog returns
/// [`PickOutcome::Cancelled`]; a missing/broken zenity returns
/// [`PickOutcome::Unavailable`].
pub async fn pick(
    peers: &[Peer],
    select_sink: bool,
    modes: Option<&[Mode]>,
    target_name: Option<&str>,
) -> PickOutcome {
    let args = build_args(peers, select_sink, modes, target_name);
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
        match parse_output(&stdout, peers, select_sink, modes) {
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

    #[test]
    fn labels_are_clean() {
        let p = peer("Fire TV | Amos\n", "2A:7B:11:05:FC:74");
        assert_eq!(peer_label(&p), "Fire TV   Amos (2A:7B:11:05:FC:74)");
        assert_eq!(mode_label(Mode::P1080_60), "1920x1080p60 (16 Mbit/s)");
    }

    #[test]
    fn modes_for_tv_only_contains_tv_supported_modes() {
        let supported = vec![
            Mode::from_cli("800x600p30").unwrap(),
            Mode::P720_60,
            Mode::P1080_30,
            Mode::from_cli("640x480p60").unwrap(),
        ];
        let ordered = modes_for_tv(&supported);
        assert_eq!(ordered.len(), supported.len());
        // Preferred modes first and unsupported preferred modes skipped.
        assert_eq!(ordered[0], Mode::P1080_30);
        assert_eq!(ordered[1], Mode::P720_60);
        assert!(!ordered.contains(&Mode::P1080_60));
        for m in &supported {
            assert!(ordered.contains(m));
        }
        assert_eq!(default_for(&supported), Some(Mode::P1080_30));
        // Remaining modes are ordered by pixel rate: 640x480p60 (18.4M px/s)
        // has a higher pixel rate than 800x600p30 (14.4M px/s).
        assert_eq!(ordered[2], Mode::P480_60);
        assert_eq!(ordered[3], Mode::from_cli("800x600p30").unwrap());
        assert_eq!(default_for(&[Mode::P480_60]), Some(Mode::P480_60));
        assert_eq!(default_for(&[]), None);
    }

    #[test]
    fn builds_args_for_sink_only_without_resolution() {
        let peers = vec![peer("Salotto", "AA:BB"), peer("Camera", "CC:DD")];
        let args = build_args(&peers, true, None, None);
        assert!(args.contains(&"--forms".to_string()));
        assert!(args.iter().any(|a| a == "--add-combo=Fire TV"));
        assert!(args.iter().all(|a| !a.contains("Resolution")));
        assert!(args.iter().all(|a| !a.contains("combo-values=1920x1080p60")));
    }

    #[test]
    fn builds_resolution_args_with_tv_supported_modes_only() {
        let peers = vec![peer("Salotto", "AA:BB")];
        let modes = vec![Mode::P1080_30, Mode::P720_60];
        let args = build_args(&peers, false, Some(&modes), Some("Salotto"));
        assert!(args.iter().all(|a| a != "--add-combo=Fire TV"));
        assert!(args.iter().any(|a| a == "--add-combo=Resolution"));
        let values = args
            .iter()
            .find(|a| a.starts_with("--combo-values="))
            .unwrap();
        assert_eq!(
            values,
            "--combo-values=1920x1080p30 (10 Mbit/s)|1280x720p60 (7 Mbit/s)"
        );
        assert!(!values.contains("1920x1080p60"));
        assert!(!values.contains("3840x2160"));
    }

    #[test]
    fn parses_resolution_selection() {
        let peers = vec![peer("Salotto", "AA:BB")];
        let modes = vec![Mode::P1080_60, Mode::P1080_30, Mode::P720_60];
        let picked = parse_output("1920x1080p30 (10 Mbit/s)\n", &peers, false, Some(&modes)).unwrap();
        assert_eq!(
            picked,
            PickOutcome::Selected {
                sink_index: None,
                mode: Some(Mode::P1080_30),
            }
        );
        // A mode not in the TV-supported list must be rejected.
        assert!(parse_output("1920x1080p60 (16 Mbit/s)\n", &peers, false, Some(&modes[1..])).is_none());
    }

    #[test]
    fn parses_sink_selection_and_rejects_unknown() {
        let peers = vec![peer("Salotto", "AA:BB"), peer("Camera", "CC:DD")];
        let picked = parse_output("Camera (CC:DD)\n", &peers, true, None).unwrap();
        assert_eq!(
            picked,
            PickOutcome::Selected {
                sink_index: Some(1),
                mode: None,
            }
        );
        assert!(parse_output("Nonexistent (XX:YY)\n", &peers, true, None).is_none());
        assert!(parse_output("", &peers, false, Some(&[Mode::P1080_60])).is_none());
    }
}
