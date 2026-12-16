//! NetworkManager D-Bus control for Wi-Fi P2P discovery and group formation.
//!
//! Discovery uses the `p2p-dev-*` device object and `StartFind`; peers come
//! from the WifiP2PPeer objects and are filtered to those advertising WFD
//! information elements. Connection creation mirrors GNOME Network Displays:
//! an in-memory `wifi-p2p` profile with our source WFD IEs, activated by
//! `AddAndActivateConnection2` with `specific_object` set to the chosen peer.
//! Teardown calls `DeactivateConnection` and deletes the volatile profile.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing::{debug, info, warn};
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Variant};

use crate::wfd::ie::{self, WfdDeviceInfo, WFD_SOURCE_IE};

const NM_DEST: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_IFACE: &str = "org.freedesktop.NetworkManager";
const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const NM_SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
const P2P_DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device.WifiP2P";
const PEER_IFACE: &str = "org.freedesktop.NetworkManager.WifiP2PPeer";

/// NM_DEVICE_TYPE_WIFI_P2P from NetworkManager's public API.
const NM_DEVICE_TYPE_WIFI_P2P: u32 = 30;

fn variant_as_string(v: &OwnedVariant) -> Option<String> {
    match &**v {
        Variant::Str(s) => Some(s.to_string()),
        Variant::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NmError {
    #[error("NetworkManager D-Bus error: {0}")]
    Zbus(#[from] zbus::Error),
    #[error("NetworkManager call timed out: {0}")]
    Timeout(String),
    #[error("no Wi-Fi P2P device found in NetworkManager (is P2P supported by the Wi-Fi driver / wpa_supplicant?)")]
    NoP2pDevice,
    #[error("unexpected NetworkManager response: {0}")]
    Unexpected(String),
}

#[derive(Debug, Clone)]
pub struct P2pDevice {
    pub path: OwnedObjectPath,
    pub interface: String,
}

#[derive(Debug, Clone)]
pub struct Peer {
    pub path: OwnedObjectPath,
    pub name: String,
    pub hw_address: String,
    #[allow(dead_code)]
    pub wfd_ies: Vec<u8>,
    pub device_info: Option<WfdDeviceInfo>,
    #[allow(dead_code)]
    pub strength: Option<u8>,
}

impl Peer {
    /// Role heuristic from the WFD IE. Kept advisory: peer selection never
    /// hides peers whose IE layout could not be decoded.
    pub fn looks_like_sink(&self) -> bool {
        self.device_info
            .as_ref()
            .map(|d| d.is_sink_capable())
            .unwrap_or(false)
    }

    pub fn role_label(&self) -> &'static str {
        match &self.device_info {
            Some(info) => info.device_type.label(),
            None => "WFD peer",
        }
    }
}

#[derive(Debug, Clone)]
pub struct P2pConnection {
    pub active_connection: OwnedObjectPath,
    pub connection_path: Option<OwnedObjectPath>,
    pub device_path: OwnedObjectPath,
    #[allow(dead_code)]
    pub peer_path: OwnedObjectPath,
}

async fn nm_call_timeout<T, F>(what: &str, secs: u64, fut: F) -> Result<T, NmError>
where
    F: std::future::Future<Output = zbus::Result<T>>,
{
    tokio::time::timeout(Duration::from_secs(secs), fut)
        .await
        .map_err(|_| NmError::Timeout(what.to_string()))?
        .map_err(NmError::Zbus)
}

async fn get_property(
    conn: &Connection,
    path: &str,
    interface: &str,
    property: &str,
) -> Result<OwnedVariant, NmError> {
    let reply = nm_call_timeout(
        &format!("Properties.Get {property}"),
        5,
        conn.call_method(
            Some(NM_DEST),
            path,
            Some(PROPS_IFACE),
            "Get",
            &(interface, property),
        ),
    )
    .await?;
    reply
        .body()
        .deserialize::<OwnedVariant>()
        .map_err(|e| NmError::Unexpected(format!("Properties.Get {property} reply: {e}")))
}

async fn get_all_properties(
    conn: &Connection,
    path: &str,
    interface: &str,
) -> Result<HashMap<String, OwnedVariant>, NmError> {
    let reply = nm_call_timeout(
        "Properties.GetAll",
        5,
        conn.call_method(
            Some(NM_DEST),
            path,
            Some(PROPS_IFACE),
            "GetAll",
            &interface,
        ),
    )
    .await?;
    reply
        .body()
        .deserialize::<HashMap<String, OwnedVariant>>()
        .map_err(|e| NmError::Unexpected(format!("Properties.GetAll reply: {e}")))
}

/// Connect to the system bus and return the system bus connection.
pub async fn system_connection() -> Result<Connection, NmError> {
    Ok(Connection::system().await?)
}

/// Find the NetworkManager Wi-Fi P2P management device (e.g. p2p-dev-wlp5s0).
pub async fn find_p2p_device(conn: &Connection) -> Result<P2pDevice, NmError> {
    let reply = nm_call_timeout(
        "GetDevices",
        5,
        conn.call_method(
            Some(NM_DEST),
            NM_PATH,
            Some(NM_IFACE),
            "GetDevices",
            &(),
        ),
    )
    .await?;
    let devices: Vec<OwnedObjectPath> = reply
        .body()
        .deserialize()
        .map_err(|e| NmError::Unexpected(format!("GetDevices reply: {e}")))?;
    debug!(count = devices.len(), "NetworkManager devices enumerated");
    for dev in devices {
        let path = dev.as_str().to_string();
        let Ok(dev_type_val) = get_property(conn, &path, DEVICE_IFACE, "DeviceType").await else {
            continue;
        };
        let Ok(dev_type) = u32::try_from(&dev_type_val) else {
            continue;
        };
        if dev_type != NM_DEVICE_TYPE_WIFI_P2P {
            continue;
        }
        let interface = get_property(conn, &path, DEVICE_IFACE, "Interface")
            .await
            .ok()
            .and_then(|v| variant_as_string(&v))
            .unwrap_or_else(|| "p2p-dev".to_string());
        debug!(%path, %interface, "found Wi-Fi P2P device");
        return Ok(P2pDevice {
            path: dev,
            interface,
        });
    }
    Err(NmError::NoP2pDevice)
}

/// Start P2P discovery. Uses NetworkManager's default 30 s find timeout;
/// callers should not restart it every few seconds (overlapping finds are
/// rejected by wpa_supplicant and can wedge discovery).
pub async fn start_find(conn: &Connection, device: &P2pDevice) -> Result<(), NmError> {
    let options: HashMap<&str, Variant<'_>> = HashMap::new();
    nm_call_timeout(
        "WifiP2P.StartFind",
        5,
        conn.call_method(
            Some(NM_DEST),
            device.path.as_str(),
            Some(P2P_DEVICE_IFACE),
            "StartFind",
            &options,
        ),
    )
    .await
    .map(|_| ())
}

/// Read the current NetworkManager peer list and keep peers that advertise
/// WFD information elements. Peers with a sink-like role sort first.
pub async fn list_wfd_peers(conn: &Connection, device: &P2pDevice) -> Result<Vec<Peer>, NmError> {
    let peers_val = get_property(conn, device.path.as_str(), P2P_DEVICE_IFACE, "Peers").await?;
    let peer_paths: Vec<OwnedObjectPath> = Vec::try_from(peers_val)
        .map_err(|e| NmError::Unexpected(format!("Peers property: {e}")))?;
    let mut out = Vec::new();
    for peer_path in peer_paths {
        let path_str = peer_path.as_str().to_string();
        let mut props = match get_all_properties(conn, &path_str, PEER_IFACE).await {
            Ok(p) => p,
            Err(e) => {
                debug!(peer = %path_str, "could not read peer properties: {e}");
                continue;
            }
        };
        let name = props
            .get("Name")
            .and_then(|v| variant_as_string(v))
            .unwrap_or_default();
        let hw_address = props
            .get("HwAddress")
            .and_then(|v| variant_as_string(v))
            .unwrap_or_default();
        let strength = props
            .get("Strength")
            .and_then(|v| u8::try_from(v).ok());
        // NetworkManager's D-Bus property is spelled "WfdIEs" (capital E),
        // while the libnm getter is wfd_ies. Accept the older spelling too.
        let wfd_val = props
            .remove("WfdIEs")
            .or_else(|| props.remove("WfdIes"));
        let wfd_ies: Vec<u8> = wfd_val
            .and_then(|v| Vec::<u8>::try_from(v).ok())
            .unwrap_or_default();
        if wfd_ies.is_empty() {
            debug!(name, hw_address, "ignoring peer without WFD IEs");
            continue;
        }
        let device_info = ie::parse_device_info(&wfd_ies);
        out.push(Peer {
            path: peer_path,
            name,
            hw_address,
            wfd_ies,
            device_info,
            strength,
        });
    }
    out.sort_by(|a, b| {
        b.looks_like_sink()
            .cmp(&a.looks_like_sink())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

fn make_uuid(peer_path: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut h: u64 = 0xcbf29ce484222325;
    for b in std::process::id()
        .to_le_bytes()
        .into_iter()
        .chain(nanos.to_le_bytes())
        .chain(peer_path.bytes())
    {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        (h & 0xffff_ffff) as u32,
        ((h >> 32) & 0xffff) as u16,
        ((h >> 48) & 0x0fff) as u16,
        ((h >> 16) & 0x0fff) as u16,
        (h & 0x0000_ffff_ffff_ffff) as u64 & 0xffff_ffff_ffff
    )
}

/// Create and activate an in-memory Wi-Fi P2P connection to `peer`.
pub async fn connect_p2p(
    conn: &Connection,
    device: &P2pDevice,
    peer: &Peer,
) -> Result<P2pConnection, NmError> {
    let mut connection: HashMap<&str, HashMap<&str, Variant<'_>>> = HashMap::new();

    let profile_id = format!("screenshare-wfd-{}", std::process::id());
    let uuid = make_uuid(peer.path.as_str());
    let mut conn_settings: HashMap<&str, Variant<'_>> = HashMap::new();
    conn_settings.insert("id", Variant::from(profile_id.as_str()));
    conn_settings.insert("uuid", Variant::from(uuid.as_str()));
    conn_settings.insert("type", Variant::from("wifi-p2p"));
    conn_settings.insert("autoconnect", Variant::from(false));
    connection.insert("connection", conn_settings);

    // The WFD source advertisement (same 9 bytes GNOME Network Displays
    // sends): source, session available, control port 7236, 200 Mbit/s.
    let mut p2p_settings: HashMap<&str, Variant<'_>> = HashMap::new();
    p2p_settings.insert("wfd-ies", Variant::from(WFD_SOURCE_IE.to_vec()));
    connection.insert("wifi-p2p", p2p_settings);

    let mut ipv4: HashMap<&str, Variant<'_>> = HashMap::new();
    ipv4.insert("method", Variant::from("auto"));
    ipv4.insert("never-default", Variant::from(true));
    connection.insert("ipv4", ipv4);

    let mut ipv6: HashMap<&str, Variant<'_>> = HashMap::new();
    ipv6.insert("method", Variant::from("auto"));
    ipv6.insert("never-default", Variant::from(true));
    ipv6.insert("may-fail", Variant::from(true));
    connection.insert("ipv6", ipv6);

    let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
    options.insert("bind-activation", Variant::from("dbus-client"));
    options.insert("persist", Variant::from("volatile"));

    info!(
        peer = %peer.name,
        hw = %peer.hw_address,
        device = %device.interface,
        "activating Wi-Fi Direct connection"
    );
    let reply = nm_call_timeout(
        "AddAndActivateConnection2",
        60,
        conn.call_method(
            Some(NM_DEST),
            NM_PATH,
            Some(NM_IFACE),
            "AddAndActivateConnection2",
            &(connection, device.path.clone(), peer.path.clone(), options),
        ),
    )
    .await?;
    let (connection_path, active_connection, result) = reply
        .body()
        .deserialize::<(OwnedObjectPath, OwnedObjectPath, HashMap<String, OwnedVariant>)>()
        .map_err(|e| {
            NmError::Unexpected(format!("AddAndActivateConnection2 reply: {e}"))
        })?;
    debug!(
        connection = %connection_path,
        active = %active_connection,
        keys = ?result.keys().collect::<Vec<_>>(),
        "Wi-Fi Direct connection activation returned"
    );
    Ok(P2pConnection {
        active_connection,
        connection_path: Some(connection_path),
        device_path: device.path.clone(),
        peer_path: peer.path.clone(),
    })
}

/// Tear down the active P2P connection and remove the volatile profile.
/// Best-effort and idempotent: errors are logged.
pub async fn teardown(conn: &Connection, state: &P2pConnection) {
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        conn.call_method(
            Some(NM_DEST),
            NM_PATH,
            Some(NM_IFACE),
            "DeactivateConnection",
            &state.active_connection,
        ),
    )
    .await;
    match res {
        Ok(Ok(_)) => debug!(
            active = %state.active_connection,
            "deactivated Wi-Fi Direct connection"
        ),
        Ok(Err(e)) => debug!("DeactivateConnection failed (ignored): {e}"),
        Err(_) => warn!("timed out deactivating Wi-Fi Direct connection"),
    }
    if let Some(conn_path) = &state.connection_path {
        let res = tokio::time::timeout(
            Duration::from_secs(3),
            conn.call_method(
                Some(NM_DEST),
                NM_SETTINGS_PATH,
                Some(NM_SETTINGS_IFACE),
                "Delete",
                conn_path,
            ),
        )
        .await;
        match res {
            Ok(Ok(_)) => debug!(path = %conn_path, "deleted temporary P2P profile"),
            Ok(Err(e)) => debug!("deleting temporary P2P profile failed (ignored): {e}"),
            Err(_) => debug!("deleting temporary P2P profile timed out (ignored)"),
        }
    }
    // Also disconnect the P2P device itself in case the active connection was
    // already gone and NM kept the group alive.
    let res = tokio::time::timeout(
        Duration::from_secs(3),
        conn.call_method(
            Some(NM_DEST),
            state.device_path.as_str(),
            Some(DEVICE_IFACE),
            "Disconnect",
            &(),
        ),
    )
    .await;
    if let Ok(Err(e)) = res {
        debug!("P2P device Disconnect failed (ignored): {e}");
    }
}

/// Poll for a P2P group interface with an IPv4 address until `timeout`
/// elapses. Returns the first `(interface, ipv4)`.
pub async fn wait_for_p2p_ipv4(timeout: Duration) -> Option<(String, Ipv4Addr)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(found) = crate::iface::first_p2p_ipv4() {
            return Some(found);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_is_well_formed() {
        let u = make_uuid("/org/freedesktop/NetworkManager/WifiP2PPeer/1234");
        let parts: Vec<&str> = u.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 4);
        assert_eq!(parts[2].len(), 4);
        assert!(parts[2].starts_with('4'));
        assert_eq!(parts[3].len(), 4);
        assert!(parts[3].starts_with('8'));
        assert_eq!(parts[4].len(), 12);
        assert!(u.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    }
}
