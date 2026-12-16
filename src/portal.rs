//! xdg-desktop-portal ScreenCast session (Mutter / GNOME Wayland).
//!
//! Flow:
//! * `CreateSession` with handle/session tokens
//! * `SelectSources`: monitor source, embedded cursor, single stream
//! * `Start`: user approves the GNOME screen-share dialog; results contain
//!   `streams` with the PipeWire node id
//! * `OpenPipeWireRemote`: returns a PipeWire fd for the stream
//!
//! The portal version on the target machine is 5, where stream node ids are
//! still the supported way to attach `pipewiresrc` (with the remote fd).

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use tracing::{debug, info};
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Proxy, Variant};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";

/// Maximum time to wait for the user to answer a portal dialog.
const PORTAL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(180);
/// Timeout for quick portal method calls.
const PORTAL_CALL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum PortalError {
    #[error("portal D-Bus error: {0}")]
    Zbus(#[from] zbus::Error),
    #[error("portal call timed out: {0}")]
    Timeout(String),
    #[error("screen share request was cancelled or denied by the user")]
    Cancelled,
    #[error("screen share session ended unexpectedly")]
    Ended,
    #[error("portal returned an unexpected response: {0}")]
    Unexpected(String),
}

type ResponseStream = std::pin::Pin<
    Box<dyn futures_util::Stream<Item = zbus::Message> + Send>,
>;

pub struct PortalSession {
    conn: Connection,
    session_handle: OwnedObjectPath,
    node_id: u32,
    stream_size: Option<(u32, u32)>,
    fd: OwnedFd,
    closed: bool,
}

impl PortalSession {
    /// Run the full ScreenCast portal flow. This opens the GNOME screen
    /// share dialog and waits for the user to approve sharing a monitor.
    pub async fn start() -> Result<Self, PortalError> {
        let conn = Connection::session().await?;
        Self::start_with_connection(conn).await
    }

    async fn start_with_connection(conn: Connection) -> Result<Self, PortalError> {
        let nonce = unique_nonce();

        // --- CreateSession ---
        let create_token = format!("ss_create_{}", &nonce[0..8]);
        let create_path = predicted_request_path(&conn, &create_token);
        let mut create_stream = subscribe_response(&conn, &create_path).await?;
        let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
        options.insert("handle_token", Variant::from(create_token.as_str()));
        let session_token = format!("ss_session_{}", &nonce[8..16]);
        options.insert("session_handle_token", Variant::from(session_token.as_str()));
        let _reply = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            conn.call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(SCREENCAST_IFACE),
                "CreateSession",
                &options,
            ),
        )
        .await
        .map_err(|_| PortalError::Timeout("CreateSession".into()))??;
        let (code, results) = wait_response(&mut create_stream, "CreateSession").await?;
        check_response(code, "CreateSession")?;
        let session_handle_str = results
            .get("session_handle")
            .and_then(variant_as_string)
            .ok_or_else(|| {
                PortalError::Unexpected("CreateSession response missing session_handle".into())
            })?;
        let session_handle = OwnedObjectPath::try_from(session_handle_str)
            .map_err(|e| PortalError::Unexpected(format!("invalid session_handle path: {e}")))?;
        debug!(session = %session_handle, "portal session created");

        // Close the session on any failure from here on so GNOME does not
        // keep a stale screen-share indicator around.
        let result = Self::select_and_start(&conn, &session_handle, &nonce).await;
        let (node_id, fd, stream_size) = match result {
            Ok(v) => v,
            Err(e) => {
                close_portal_session(&conn, &session_handle).await;
                return Err(e);
            }
        };

        info!(node_id, ?stream_size, "portal monitor capture ready");
        Ok(PortalSession {
            conn,
            session_handle,
            node_id,
            stream_size,
            fd,
            closed: false,
        })
    }

    async fn select_and_start(
        conn: &Connection,
        session_handle: &OwnedObjectPath,
        nonce: &str,
    ) -> Result<(u32, OwnedFd, Option<(u32, u32)>), PortalError> {
        // --- SelectSources ---
        let select_token = format!("ss_select_{}", &nonce[8..16]);
        let select_path = predicted_request_path(conn, &select_token);
        let mut select_stream = subscribe_response(conn, &select_path).await?;
        let mut select_opts: HashMap<&str, Variant<'_>> = HashMap::new();
        select_opts.insert("handle_token", Variant::from(select_token.as_str()));
        // Source type bitmask: 1 = MONITOR.
        select_opts.insert("types", Variant::from(1u32));
        select_opts.insert("multiple", Variant::from(false));
        // Cursor mode 2 = embedded in the video stream.
        select_opts.insert("cursor_mode", Variant::from(2u32));
        select_opts.insert("persist_mode", Variant::from(0u32));
        let _reply = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            conn.call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(SCREENCAST_IFACE),
                "SelectSources",
                &(session_handle.clone(), select_opts),
            ),
        )
        .await
        .map_err(|_| PortalError::Timeout("SelectSources".into()))??;
        let (code, _results) = wait_response(&mut select_stream, "SelectSources").await?;
        check_response(code, "SelectSources")?;
        debug!("portal sources selected (monitor, embedded cursor)");

        // --- Start ---
        let start_token = format!("ss_start_{}", &nonce[16..24]);
        let start_path = predicted_request_path(conn, &start_token);
        let mut start_stream = subscribe_response(conn, &start_path).await?;
        let mut start_opts: HashMap<&str, Variant<'_>> = HashMap::new();
        start_opts.insert("handle_token", Variant::from(start_token.as_str()));
        let _reply = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            conn.call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(SCREENCAST_IFACE),
                "Start",
                &(session_handle.clone(), "", start_opts),
            ),
        )
        .await
        .map_err(|_| PortalError::Timeout("Start".into()))??;
        let (code, mut results) = wait_response(&mut start_stream, "Start").await?;
        check_response(code, "Start")?;

        let streams_val = results
            .remove("streams")
            .ok_or_else(|| PortalError::Unexpected("Start response missing streams".into()))?;
        let streams = variant_as_streams(streams_val)?;
        let (node_id, props) = streams
            .into_iter()
            .next()
            .ok_or_else(|| PortalError::Unexpected("portal returned no screen streams".into()))?;
        let stream_size = extract_stream_size(&props);
        debug!(node_id, ?stream_size, "portal stream received");

        // --- OpenPipeWireRemote ---
        let empty: HashMap<&str, Variant<'_>> = HashMap::new();
        let reply = tokio::time::timeout(
            PORTAL_CALL_TIMEOUT,
            conn.call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(SCREENCAST_IFACE),
                "OpenPipeWireRemote",
                &(session_handle.clone(), empty),
            ),
        )
        .await
        .map_err(|_| PortalError::Timeout("OpenPipeWireRemote".into()))??;
        let portal_fd: zbus::OwnedFd = reply
            .body()
            .deserialize()
            .map_err(|e| PortalError::Unexpected(format!("OpenPipeWireRemote reply: {e}")))?;
        let fd: OwnedFd = portal_fd.into();

        Ok((node_id, fd, stream_size))
    }

    pub fn node_id(&self) -> u32 {
        self.node_id
    }

    /// Size in pixels of the monitor selected in the GNOME screen-share
    /// dialog (the current PC screen resolution being captured).
    pub fn stream_size(&self) -> Option<(u32, u32)> {
        self.stream_size
    }

    /// Duplicate the portal PipeWire fd for handing to `pipewiresrc`. The
    /// returned fd is intentionally owned by the GStreamer pipeline (it may
    /// be closed by it); our original fd stays open until session close.
    pub fn dup_fd_for_pipeline(&self) -> Result<RawFd, PortalError> {
        let fd = unsafe { libc::dup(self.fd.as_raw_fd()) };
        if fd < 0 {
            return Err(PortalError::Unexpected(format!(
                "dup(portal fd) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(fd)
    }

    /// Close the portal session. Idempotent.
    pub async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        close_portal_session(&self.conn, &self.session_handle).await;
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        if !self.closed {
            // Best effort: ask the portal to close the session without
            // blocking. We spawn on the current Tokio runtime if present.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let conn = self.conn.clone();
                let path = self.session_handle.clone();
                handle.spawn(async move {
                    close_portal_session(&conn, &path).await;
                });
            }
        }
    }
}

fn unique_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{:016x}{:08x}",
        (nanos as u64) ^ ((std::process::id() as u64) << 32),
        (nanos >> 32) as u32
    )
}

/// Compute the Request object path the portal will create for a token.
/// Spec: /org/freedesktop/portal/desktop/request/SENDER/TOKEN where SENDER is
/// the unique bus name with ':' removed and '.' replaced by '_'.
pub fn predicted_request_path(conn: &Connection, token: &str) -> OwnedObjectPath {
    let sender = conn
        .unique_name()
        .map(|n| n.as_str().to_string())
        .unwrap_or_default();
    let sender = sender.trim_start_matches(':').replace('.', "_");
    OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{token}"
    ))
    .expect("valid predicted request path")
}

async fn subscribe_response(
    conn: &Connection,
    request_path: &OwnedObjectPath,
) -> Result<ResponseStream, PortalError> {
    // A dynamic proxy registers the D-Bus match rule for the Response signal
    // before the method call, so no fast response can be missed.
    let proxy = Proxy::new(conn, PORTAL_DEST, request_path.as_str(), REQUEST_IFACE).await?;
    let stream = proxy.receive_signal("Response").await?;
    Ok(Box::pin(stream))
}

fn parse_response_body(
    msg: &zbus::Message,
) -> Result<(u32, HashMap<String, OwnedVariant>), PortalError> {
    msg.body()
        .deserialize::<(u32, HashMap<String, OwnedVariant>)>()
        .map_err(|e| PortalError::Unexpected(format!("malformed Response signal: {e}")))
}

async fn wait_response(
    stream: &mut ResponseStream,
    what: &str,
) -> Result<(u32, HashMap<String, OwnedVariant>), PortalError> {
    let msg = tokio::time::timeout(PORTAL_RESPONSE_TIMEOUT, stream.next())
        .await
        .map_err(|_| PortalError::Timeout(format!("waiting for {what} response")))?;
    let Some(msg) = msg else {
        return Err(PortalError::Unexpected(format!(
            "{what}: portal response stream closed"
        )));
    };
    parse_response_body(&msg)
}

fn check_response(code: u32, what: &str) -> Result<(), PortalError> {
    match code {
        0 => Ok(()),
        1 => Err(PortalError::Cancelled),
        2 => Err(PortalError::Ended),
        other => Err(PortalError::Unexpected(format!(
            "{what} returned response code {other}"
        ))),
    }
}

/// Pull the stream `size` property (D-Bus type `(ii)`) out of the portal's
/// Start results, giving the current pixel resolution of the captured monitor.
fn extract_stream_size(props: &HashMap<String, OwnedVariant>) -> Option<(u32, u32)> {
    let v = props.get("size")?;
    match &**v {
        Variant::Structure(s) => {
            let fields = s.fields();
            if fields.len() < 2 {
                return None;
            }
            let w = i32::try_from(&fields[0]).ok()?;
            let h = i32::try_from(&fields[1]).ok()?;
            if w > 0 && h > 0 {
                Some((w as u32, h as u32))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn variant_as_string(v: &OwnedVariant) -> Option<String> {
    match &**v {
        Variant::Str(s) => Some(s.to_string()),
        Variant::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn variant_as_streams(
    v: OwnedVariant,
) -> Result<Vec<(u32, HashMap<String, OwnedVariant>)>, PortalError> {
    // OwnedVariant -> a(ua{sv}); consume by value.
    <Vec<(u32, HashMap<String, OwnedVariant>)>>::try_from(v)
        .map_err(|e| PortalError::Unexpected(format!("invalid streams result: {e}")))
}

async fn close_portal_session(conn: &Connection, session_handle: &OwnedObjectPath) {
    // Session.Close takes no arguments and has no reply body.
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        conn.call_method(
            Some(PORTAL_DEST),
            session_handle.as_str(),
            Some(SESSION_IFACE),
            "Close",
            &(),
        ),
    )
    .await;
    match res {
        Ok(Ok(_)) => debug!("portal session closed"),
        Ok(Err(e)) => debug!("portal session close failed (ignored): {e}"),
        Err(_) => debug!("portal session close timed out (ignored)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_is_hex_and_has_enough_length() {
        let n = unique_nonce();
        assert!(n.len() >= 24);
        assert!(n.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn variant_string_helpers() {
        let s: OwnedVariant = Variant::from("hello").try_into().unwrap();
        assert_eq!(variant_as_string(&s).as_deref(), Some("hello"));
        let path = zbus::ObjectPath::try_from("/org/example/Session/1").unwrap();
        let p: OwnedVariant = Variant::from(path).try_into().unwrap();
        assert_eq!(
            variant_as_string(&p).as_deref(),
            Some("/org/example/Session/1")
        );
        assert!(variant_as_string(&OwnedVariant::from(42u32)).is_none());
    }
}
