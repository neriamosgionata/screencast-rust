//! Wi-Fi Display (WFD) Information Element helpers.
//!
//! The source advertises a 9-byte payload containing a single Device
//! Information subelement: WFD source, session available, control port 7236
//! and 200 Mbit/s maximum throughput. This is the exact value that GNOME
//! Network Displays sends and that Fire TV accepts.
//!
//! Peer IEs come from NetworkManager's `WfdIes` property. Depending on the
//! source they contain either the raw subelement list or the full vendor IE
//! (OUI + type + subelements), so the parser accepts both.

/// Default WFD session management control port.
pub const WFD_CONTROL_PORT: u16 = 7236;

/// WFD source advertisement accepted by Fire TV (9 bytes).
pub const WFD_SOURCE_IE: [u8; 9] = [0x00, 0x00, 0x06, 0x00, 0x90, 0x1C, 0x44, 0x00, 0xC8];

/// WFA WFD OUI (50:6F:9A) followed by the WFD OUI type (0x0A).
const WFD_OUI_TYPE: [u8; 4] = [0x50, 0x6F, 0x9A, 0x0A];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WfdDeviceType {
    Source,
    PrimarySink,
    SecondarySink,
    DualRole,
}

impl WfdDeviceType {
    pub fn label(self) -> &'static str {
        match self {
            WfdDeviceType::Source => "source",
            WfdDeviceType::PrimarySink => "sink",
            WfdDeviceType::SecondarySink => "secondary-sink",
            WfdDeviceType::DualRole => "dual-role",
        }
    }

    /// True for roles that can display mirrored video.
    pub fn is_display_sink(self) -> bool {
        matches!(self, WfdDeviceType::PrimarySink | WfdDeviceType::DualRole)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WfdDeviceInfo {
    pub device_type: WfdDeviceType,
    pub session_available: bool,
    pub control_port: u16,
    pub max_throughput_mbps: u16,
}

impl WfdDeviceInfo {
    pub fn is_sink_capable(&self) -> bool {
        self.device_type.is_display_sink()
    }
}

/// Strip an optional vendor IE header (OUI + type) from peer IEs.
fn subelements(ies: &[u8]) -> &[u8] {
    // Full IE layout: 0xDD, len, OUI(3), OUI type. Also tolerate a payload
    // that starts directly at the OUI.
    if ies.len() >= 2 && ies[0] == 0xDD {
        let len = ies[1] as usize;
        let end = (2 + len).min(ies.len());
        return subelements(&ies[2..end]);
    }
    if ies.len() >= WFD_OUI_TYPE.len() && ies[..WFD_OUI_TYPE.len()] == WFD_OUI_TYPE {
        return &ies[WFD_OUI_TYPE.len()..];
    }
    if ies.len() >= 3 && ies[..3] == WFD_OUI_TYPE[..3] {
        return &ies[3..];
    }
    ies
}

/// Parse the first WFD Device Information subelement (ID 0) from an IE
/// payload. Returns `None` when no complete Device Information subelement is
/// present.
pub fn parse_device_info(ies: &[u8]) -> Option<WfdDeviceInfo> {
    let mut rest = subelements(ies);
    while rest.len() >= 3 {
        let id = rest[0];
        // Subelement length is big-endian per WFD Table 26. Some
        // implementations have used little-endian; accept that too when the
        // big-endian length clearly overruns the buffer.
        let be_len = u16::from_be_bytes([rest[1], rest[2]]) as usize;
        let le_len = u16::from_le_bytes([rest[1], rest[2]]) as usize;
        let (len, header_len) = if 3 + be_len <= rest.len() {
            (be_len, 3)
        } else if 3 + le_len <= rest.len() {
            (le_len, 3)
        } else {
            break;
        };
        let body = &rest[header_len..header_len + len];
        if id == 0 && body.len() >= 2 {
            let info = u16::from_be_bytes([body[0], body[1]]);
            let device_type = match info & 0x0003 {
                0 => WfdDeviceType::Source,
                1 => WfdDeviceType::PrimarySink,
                2 => WfdDeviceType::SecondarySink,
                _ => WfdDeviceType::DualRole,
            };
            // Session availability is bits 5:4 (01 = available).
            let session_available = ((info >> 4) & 0x03) == 0x01;
            let (control_port, max_throughput_mbps) = if body.len() >= 6 {
                (
                    u16::from_be_bytes([body[2], body[3]]),
                    u16::from_be_bytes([body[4], body[5]]),
                )
            } else {
                (WFD_CONTROL_PORT, 0)
            };
            return Some(WfdDeviceInfo {
                device_type,
                session_available,
                control_port,
                max_throughput_mbps,
            });
        }
        rest = &rest[header_len + len..];
    }
    None
}

/// Check whether a peer's WFD IE list indicates a display sink. Peers whose
/// IE is empty or unparsable are not considered sinks.
#[allow(dead_code)]
pub fn peer_is_sink(ies: &[u8]) -> bool {
    if ies.is_empty() {
        return false;
    }
    match parse_device_info(ies) {
        Some(info) => info.is_sink_capable(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_ie_round_trip() {
        let info = parse_device_info(&WFD_SOURCE_IE).expect("parse source IE");
        assert_eq!(info.device_type, WfdDeviceType::Source);
        assert!(info.session_available);
        assert_eq!(info.control_port, 7236);
        assert_eq!(info.max_throughput_mbps, 200);
        assert!(!info.is_sink_capable());
    }

    #[test]
    fn parses_primary_sink_ie_with_full_vendor_header() {
        // DD 0F 50 6F 9A 0A | 00 00 06 00 11 1C 44 00 C8
        let ie = [
            0xDD, 0x0F, 0x50, 0x6F, 0x9A, 0x0A, 0x00, 0x00, 0x06, 0x00, 0x11, 0x1C, 0x44, 0x00,
            0xC8,
        ];
        let info = parse_device_info(&ie).expect("parse sink IE");
        assert_eq!(info.device_type, WfdDeviceType::PrimarySink);
        assert!(info.is_sink_capable());
        assert!(info.session_available);
        assert_eq!(info.control_port, 7236);
        assert_eq!(info.max_throughput_mbps, 200);
        assert!(peer_is_sink(&ie));
    }

    #[test]
    fn parses_primary_sink_payload_without_oui() {
        let payload = [0x00, 0x00, 0x06, 0x00, 0x11, 0x1C, 0x44, 0x00, 0xC8];
        let info = parse_device_info(&payload).expect("parse payload");
        assert_eq!(info.device_type, WfdDeviceType::PrimarySink);
        assert!(peer_is_sink(&payload));
    }

    #[test]
    fn dual_role_is_sink_capable() {
        let payload = [0x00, 0x00, 0x06, 0x00, 0x13, 0x1C, 0x44, 0x00, 0xC8];
        let info = parse_device_info(&payload).unwrap();
        assert_eq!(info.device_type, WfdDeviceType::DualRole);
        assert!(info.is_sink_capable());
        assert!(peer_is_sink(&payload));
    }

    #[test]
    fn source_only_peer_is_not_selected() {
        assert!(!peer_is_sink(&WFD_SOURCE_IE));
        assert!(!peer_is_sink(&[]));
        assert!(!peer_is_sink(&[0x01, 0x02]));
    }
}
