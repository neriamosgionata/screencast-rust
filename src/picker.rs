//! Popup selection dialog implemented with the system `zenity` (GTK).
//!
//! Used when multiple Wi-Fi Display sinks are discovered and/or when the
//! user did not pass `--mode`, so the resolution can be chosen per cast.

use tokio::process::Command;
use tracing::debug;

use crate::nm::Peer;
use crate::wfd::params::Mode;

/// Resolution choices shown in the popup, highest quality first (default).
pub const PICKER_MODES: [Mode; 5] = [
    Mode::R1080p60,
    Mode::R1080p30,
    Mode::R720p60,
    Mode::R720p30,
    Mode::R480p60,
];

/// Default when no popup is available or `--mode` is omitted without a GUI.
pub const FALLBACK_MODE: Mode = Mode::R1080p60;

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

/// Build the zenity command line. Kept separate for unit tests.
pub fn build_args(
    peers: &[Peer],
    select_sink: bool,
    select_mode: bool,
    target_name: Option<&str>,
) -> Vec<String> {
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
        let values = PICKER_MODES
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
    select_mode: bool,
) -> Option<PickOutcome> {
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
        let mode_labels: Vec<String> = PICKER_MODES.iter().map(|m| mode_label(*m)).collect();
        let pos = mode_labels.iter().position(|l| l == line)?;
        Some(PICKER_MODES[pos])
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
    select_mode: bool,
    target_name: Option<&str>,
) -> PickOutcome {
    let args = build_args(peers, select_sink, select_mode, target_name);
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
        match parse_output(&stdout, peers, select_sink, select_mode) {
            Some(outcome) => outcome,
            // A successful exit without parsable output should not happen,
            // but treat it as cancelled rather than guessing.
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
        assert_eq!(mode_label(Mode::R1080p60), "1920x1080p60 (16 Mbit/s)");
    }

    #[test]
    fn builds_args_for_sink_and_resolution() {
        let peers = vec![peer("Salotto", "AA:BB"), peer("Camera", "CC:DD")];
        let args = build_args(&peers, true, true, None);
        assert!(args.contains(&"--forms".to_string()));
        assert!(args.iter().any(|a| a == "--add-combo=Fire TV"));
        assert!(args.iter().any(|a| a == "--combo-values=Salotto (AA:BB)|Camera (CC:DD)"));
        assert!(args.iter().any(|a| a == "--add-combo=Resolution"));
        assert!(args.iter().any(|a| a.starts_with("--combo-values=1920x1080p60 (16 Mbit/s)|")));
    }

    #[test]
    fn parses_both_selections() {
        let peers = vec![peer("Salotto", "AA:BB"), peer("Camera", "CC:DD")];
        let out = "Camera (CC:DD)\n1920x1080p30 (10 Mbit/s)\n";
        let picked = parse_output(out, &peers, true, true).unwrap();
        assert_eq!(
            picked,
            PickOutcome::Selected {
                sink_index: Some(1),
                mode: Some(Mode::R1080p30),
            }
        );
    }

    #[test]
    fn parses_resolution_only() {
        let peers = vec![peer("Salotto", "AA:BB")];
        let out = "1920x1080p60 (16 Mbit/s)\n";
        let picked = parse_output(out, &peers, false, true).unwrap();
        assert_eq!(
            picked,
            PickOutcome::Selected {
                sink_index: None,
                mode: Some(Mode::R1080p60),
            }
        );
    }

    #[test]
    fn rejects_unknown_selection() {
        let peers = vec![peer("Salotto", "AA:BB")];
        assert!(parse_output("Nonexistent (XX:YY)\n", &peers, true, false).is_none());
        assert!(parse_output("", &peers, false, true).is_none());
    }
}
