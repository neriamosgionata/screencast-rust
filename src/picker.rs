//! Popup selection dialog implemented with the system `zenity` (GTK).
//!
//! Used when multiple Wi-Fi Display sinks are discovered and/or when the
//! user did not pass `--mode`, so the resolution can be chosen per cast.

use tokio::process::Command;
use tracing::debug;

use crate::nm::Peer;
use crate::wfd::params::Mode;

/// Default when no popup is available or `--mode` is omitted without a GUI.
pub const FALLBACK_MODE: Mode = Mode::P1080_60;

/// Resolution choices shown in the popup: the five common modes first
/// (default 1080p60), then every other progressive WFD mode ordered from
/// highest pixel rate to lowest.
pub fn picker_modes() -> Vec<Mode> {
    let preferred = [
        Mode::P1080_60,
        Mode::P1080_30,
        Mode::P720_60,
        Mode::P720_30,
        Mode::P480_60,
    ];
    let mut out: Vec<Mode> = preferred.into_iter().collect();
    let mut rest: Vec<Mode> = Mode::all_progressive()
        .into_iter()
        .filter(|m| !out.contains(m))
        .collect();
    rest.sort_by(|a, b| {
        let pa = a.width as u64 * a.height as u64 * a.fps as u64;
        let pb = b.width as u64 * b.height as u64 * b.fps as u64;
        pb.cmp(&pa)
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.fps.cmp(&a.fps))
            .then_with(|| a.label().cmp(&b.label()))
    });
    out.extend(rest);
    out
}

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
        let values = picker_modes()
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
        let modes = picker_modes();
        let pos = modes.iter().position(|m| mode_label(*m) == *line)?;
        Some(modes[pos])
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
        assert_eq!(mode_label(Mode::P1080_60), "1920x1080p60 (16 Mbit/s)");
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
                mode: Some(Mode::P1080_30),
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
                mode: Some(Mode::P1080_60),
            }
        );
    }

    #[test]
    fn offers_all_progressive_modes_without_duplicates() {
        let modes = picker_modes();
        assert_eq!(modes[0], Mode::P1080_60);
        assert_eq!(modes.len(), Mode::all_progressive().len());
        assert!(modes.iter().all(|m| !m.interlaced));
        let mut labels: Vec<String> = modes.iter().map(|m| m.label()).collect();
        labels.sort();
        labels.dedup();
        assert_eq!(labels.len(), modes.len());
        assert!(modes.contains(&Mode::P1080_60));
        let uhd30 = Mode::from_cli("4k30").unwrap();
        let uhd60 = Mode::from_cli("4k60").unwrap();
        assert_eq!((uhd30.width, uhd30.height, uhd30.fps), (3840, 2160, 30));
        assert_eq!((uhd60.width, uhd60.height, uhd60.fps), (3840, 2160, 60));
        assert!(modes.contains(&uhd30));
        assert!(modes.contains(&uhd60));
        assert!(modes.contains(&Mode::from_cli("1440p60").unwrap()));
        assert!(modes.contains(&Mode::from_cli("1600p30").unwrap()));
        assert_eq!(picker_modes().len(), 67);
    }

    #[test]
    fn rejects_unknown_selection() {
        let peers = vec![peer("Salotto", "AA:BB")];
        assert!(parse_output("Nonexistent (XX:YY)\n", &peers, true, false).is_none());
        assert!(parse_output("", &peers, false, true).is_none());
    }
}
