//! WFD RTSP session state machine.
//!
//! The sink connects to the source's RTSP control port. The source drives
//! capability negotiation (M1–M5), answers the sink's SETUP/PLAY/GET_PARAMETER
//! requests (M6, M7, M13), and keeps the session alive with periodic M16
//! `GET_PARAMETER` requests.
//!
//! Media is started by the orchestrator when it receives [`WfdEvent::Play`].

use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::BytesMut;
use tokio::io::{AsyncReadExt, AsyncWriteExt, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::wfd::params::{m3_query_body, SelectedFormats, SinkParams};
use crate::wfd::rtsp::{parse_message, request, response, RtspMessage, RtspStart, WFD_PUBLIC};

/// WFD default RTSP control port.
pub const DEFAULT_CONTROL_PORT: u16 = 7236;
/// Session timeout advertised in SETUP/PLAY responses (seconds).
pub const SESSION_TIMEOUT_SECS: u32 = 30;
/// Our M16 keep-alive cadence; must be below `SESSION_TIMEOUT_SECS - 5`.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
/// Handshake exchanges must make progress within this window.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// Abort a streaming session if nothing arrives from the sink for this long.
pub const SINK_QUIET_TIMEOUT: Duration = Duration::from_secs(75);

const PUBLIC_METHODS: &str = "org.wfa.wfd1.0, OPTIONS, GET_PARAMETER, SET_PARAMETER, SETUP, PLAY, PAUSE, TEARDOWN";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayInfo {
    pub sink_ip: IpAddr,
    pub rtp_port: u16,
    pub local_ip: IpAddr,
    pub selected: SelectedFormats,
}

#[derive(Debug, Clone)]
pub enum WfdEvent {
    /// Sent once after M3: the sink's advertised video/audio capabilities.
    /// The orchestrator chooses a mode (possibly via the user popup) and
    /// sends the SelectedFormats back on the session's selection channel.
    Capabilities(SinkParams),
    Play(PlayInfo),
    IdrRequest,
    Ended { error: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    AwaitM1,
    WaitM2,
    AwaitM3,
    AwaitSelection,
    AwaitM4,
    WaitSetup,
    WaitPlay,
    Streaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    M1,
    M3,
    M4,
}

struct Session {
    phase: Phase,
    session_id: String,
    next_cseq: u32,
    pending: Option<(u32, Pending)>,
    m2_done: bool,
    selected: Option<SelectedFormats>,
    setup_ports: Option<(u16, u16)>,
    peer: SocketAddr,
    local: SocketAddr,
    events: mpsc::UnboundedSender<WfdEvent>,
    deadline: Option<Instant>,
    keepalive_next: Option<Instant>,
    last_rx: Instant,
}

impl Session {
    fn new(
        peer: SocketAddr,
        local: SocketAddr,
        events: mpsc::UnboundedSender<WfdEvent>,
    ) -> Self {
        let now = Instant::now();
        Session {
            phase: Phase::AwaitM1,
            session_id: make_session_id(peer),
            next_cseq: 1,
            pending: None,
            m2_done: false,
            selected: None,
            setup_ports: None,
            peer,
            local,
            events,
            deadline: Some(now + HANDSHAKE_TIMEOUT),
            keepalive_next: None,
            last_rx: now,
        }
    }

    fn alloc_cseq(&mut self) -> u32 {
        let cseq = self.next_cseq;
        self.next_cseq = self.next_cseq.wrapping_add(1).max(1);
        cseq
    }

    fn reset_deadline(&mut self) {
        self.deadline = Some(Instant::now() + HANDSHAKE_TIMEOUT);
    }

    async fn write_msg(
        &mut self,
        write: &mut WriteHalf<TcpStream>,
        msg: &RtspMessage,
    ) -> Result<(), String> {
        let bytes = msg.encode();
        write
            .write_all(&bytes)
            .await
            .map_err(|e| format!("failed writing to sink RTSP socket: {e}"))?;
        Ok(())
    }

    async fn send_m1(&mut self, write: &mut WriteHalf<TcpStream>) -> Result<(), String> {
        let cseq = self.alloc_cseq();
        let msg = request(
            "OPTIONS",
            "*",
            cseq,
            &[("Require", WFD_PUBLIC)],
            "",
        );
        self.pending = Some((cseq, Pending::M1));
        self.phase = Phase::AwaitM1;
        self.reset_deadline();
        debug!(cseq, "-> M1 OPTIONS * (Require: {WFD_PUBLIC})");
        self.write_msg(write, &msg).await
    }

    async fn send_m3(&mut self, write: &mut WriteHalf<TcpStream>) -> Result<(), String> {
        let cseq = self.alloc_cseq();
        let body = m3_query_body();
        let msg = request(
            "GET_PARAMETER",
            "rtsp://localhost/wfd1.0",
            cseq,
            &[("Content-Type", "text/parameters")],
            &body,
        );
        self.pending = Some((cseq, Pending::M3));
        self.phase = Phase::AwaitM3;
        self.reset_deadline();
        debug!(cseq, "-> M3 GET_PARAMETER (sink capabilities)");
        self.write_msg(write, &msg).await
    }

    async fn send_m4(&mut self, write: &mut WriteHalf<TcpStream>) -> Result<(), String> {
        let selected = self
            .selected
            .clone()
            .ok_or_else(|| "internal error: M4 without selected formats".to_string())?;
        let presentation = format!(
            "rtsp://{}:{}/wfd1.0/streamid=0",
            self.local.ip(),
            self.local.port()
        );
        let body = selected.m4_body(&presentation);
        let cseq = self.alloc_cseq();
        let msg = request(
            "SET_PARAMETER",
            "rtsp://localhost/wfd1.0",
            cseq,
            &[("Content-Type", "text/parameters")],
            &body,
        );
        self.pending = Some((cseq, Pending::M4));
        self.phase = Phase::AwaitM4;
        self.reset_deadline();
        info!(
            mode = %selected.mode,
            rtp_port = selected.rtp_port0,
            "-> M4 SET_PARAMETER (selected {} video, audio={})",
            selected.mode,
            selected.audio.is_some()
        );
        debug!(body = %body.trim(), "M4 body");
        self.write_msg(write, &msg).await
    }

    async fn send_m5(&mut self, write: &mut WriteHalf<TcpStream>) -> Result<(), String> {
        let cseq = self.alloc_cseq();
        let msg = request(
            "SET_PARAMETER",
            "rtsp://localhost/wfd1.0",
            cseq,
            &[("Content-Type", "text/parameters")],
            "wfd_trigger_method: SETUP\r\n",
        );
        self.pending = None;
        self.phase = Phase::WaitSetup;
        self.reset_deadline();
        debug!(cseq, "-> M5 SET_PARAMETER (wfd_trigger_method: SETUP)");
        self.write_msg(write, &msg).await
    }

    async fn handle_message(
        &mut self,
        write: &mut WriteHalf<TcpStream>,
        msg: RtspMessage,
    ) -> Result<bool, String> {
        self.last_rx = Instant::now();
        match &msg.start {
            RtspStart::Request { method, url } => {
                debug!(method = %method, url = %url, cseq = ?msg.cseq(), body_len = msg.body.len(), "<- sink request");
            }
            RtspStart::Response { status, .. } => {
                debug!(status, cseq = ?msg.cseq(), body_len = msg.body.len(), "<- sink response");
            }
        }
        match msg.start.clone() {
            RtspStart::Response { status, reason } => {
                self.handle_response(write, &msg, status, &reason).await
            }
            RtspStart::Request { method, url } => {
                self.handle_request(write, &msg, &method, &url).await
            }
        }
    }

    async fn handle_response(
        &mut self,
        write: &mut WriteHalf<TcpStream>,
        msg: &RtspMessage,
        status: u16,
        reason: &str,
    ) -> Result<bool, String> {
        let cseq = msg.cseq();
        let Some((expected, kind)) = self.pending else {
            // Response to M5 or to a keep-alive; nothing else to do.
            debug!(cseq = ?cseq, status, "ignoring RTSP response");
            return Ok(false);
        };
        if cseq != Some(expected) {
            debug!(cseq = ?cseq, expected, "ignoring RTSP response with unexpected CSeq");
            return Ok(false);
        }
        if !(200..300).contains(&status) {
            let label = match kind {
                Pending::M1 => "M1 OPTIONS",
                Pending::M3 => "M3 GET_PARAMETER",
                Pending::M4 => "M4 SET_PARAMETER",
            };
            return Err(format!("sink rejected {label}: RTSP {status} {reason}"));
        }
        match kind {
            Pending::M1 => {
                debug!("<- M1 200 OK");
                if self.m2_done {
                    self.send_m3(write).await?;
                } else {
                    self.pending = None;
                    self.phase = Phase::WaitM2;
                    self.reset_deadline();
                }
            }
            Pending::M3 => {
                debug!("<- M3 200 OK");
                let body = msg.body_str();
                let short: String = body.chars().take(1200).collect();
                debug!(body = %short, "M3 capability response body");
                let params = SinkParams::parse(&body).map_err(|e| {
                    format!("could not parse sink capabilities from M3 response: {e}")
                })?;
                info!(
                    rtp_port0 = params.rtp_port0,
                    rtp_port1 = params.rtp_port1,
                    video_codecs = params.video_codecs.len(),
                    audio_codecs = params.audio_codecs.len(),
                    idr_request = params.idr_request_capability,
                    "sink capabilities"
                );
                // Pause negotiation until the orchestrator has chosen a
                // mode for this specific TV (possibly via the user popup).
                let _ = self.events.send(WfdEvent::Capabilities(params));
                self.pending = None;
                self.phase = Phase::AwaitSelection;
                // Generous wait for the user: 5 minutes. A sink disconnect
                // still ends the session because the read loop stays active.
                self.deadline = Some(Instant::now() + Duration::from_secs(300));
            }
            Pending::M4 => {
                debug!("<- M4 200 OK");
                self.send_m5(write).await?;
            }
        }
        Ok(false)
    }

    async fn handle_request(
        &mut self,
        write: &mut WriteHalf<TcpStream>,
        msg: &RtspMessage,
        method: &str,
        url: &str,
    ) -> Result<bool, String> {
        let cseq = msg.cseq();
        match method.to_ascii_uppercase().as_str() {
            "OPTIONS" => {
                let resp = response(
                    cseq,
                    200,
                    "OK",
                    &[("Public", PUBLIC_METHODS)],
                    "",
                );
                self.write_msg(write, &resp).await?;
                debug!(cseq = ?cseq, "-> M2 200 OK (OPTIONS)");
                if !self.m2_done {
                    self.m2_done = true;
                    match self.phase {
                        Phase::WaitM2 => self.send_m3(write).await?,
                        Phase::AwaitM1 => { /* M3 follows once M1 response arrives */ }
                        _ => {}
                    }
                }
                Ok(false)
            }
            "SETUP" => {
                let ports = msg
                    .header("Transport")
                    .and_then(parse_transport_ports);
                self.setup_ports = ports;
                let (p0, p1) = ports.unwrap_or_else(|| {
                    self.selected
                        .as_ref()
                        .map(|s| (s.rtp_port0, s.rtp_port1))
                        .unwrap_or((0, 0))
                });
                let session = format!("{};timeout={}", self.session_id, SESSION_TIMEOUT_SECS);
                let transport = format!(
                    "RTP/AVP/UDP;unicast;client_port={}-{};mode=play",
                    p0, p1
                );
                let resp = response(
                    cseq,
                    200,
                    "OK",
                    &[
                        ("Session", session.as_str()),
                        ("Transport", transport.as_str()),
                    ],
                    "",
                );
                self.write_msg(write, &resp).await?;
                self.phase = Phase::WaitPlay;
                self.pending = None;
                self.reset_deadline();
                debug!(
                    cseq = ?cseq,
                    transport = msg.header("Transport").unwrap_or("-"),
                    "-> M6 200 OK (SETUP)"
                );
                Ok(false)
            }
            "PLAY" => {
                if self.phase != Phase::WaitPlay {
                    debug!(?self.phase, "PLAY received in unexpected phase; accepting anyway");
                }
                let Some(selected) = self.selected.clone() else {
                    return Err("PLAY received before format negotiation completed".into());
                };
                let session = format!("{};timeout={}", self.session_id, SESSION_TIMEOUT_SECS);
                let resp = response(cseq, 200, "OK", &[("Session", session.as_str())], "");
                self.write_msg(write, &resp).await?;
                let rtp_port = self
                    .setup_ports
                    .map(|(p0, _)| p0)
                    .filter(|p| *p != 0)
                    .unwrap_or(selected.rtp_port0);
                let play = PlayInfo {
                    sink_ip: self.peer.ip(),
                    rtp_port,
                    local_ip: self.local.ip(),
                    selected,
                };
                info!(
                    sink = %play.sink_ip,
                    rtp_port = play.rtp_port,
                    local_ip = %play.local_ip,
                    "-> M7 200 OK (PLAY); media start requested"
                );
                let _ = self.events.send(WfdEvent::Play(play));
                self.phase = Phase::Streaming;
                self.pending = None;
                self.deadline = None;
                self.keepalive_next = Some(Instant::now() + KEEPALIVE_INTERVAL);
                Ok(false)
            }
            "GET_PARAMETER" => {
                // A sink GET_PARAMETER is either an M13 IDR request or a
                // keep-alive probe. Reply 200 in both cases.
                let resp = response(cseq, 200, "OK", &[], "");
                self.write_msg(write, &resp).await?;
                let wants_idr = msg.body_str().to_ascii_lowercase().contains("wfd_idr_request")
                    || url.to_ascii_lowercase().contains("wfd_idr_request");
                if wants_idr {
                    debug!(cseq = ?cseq, "sink requested IDR (wfd_idr_request)");
                    let _ = self.events.send(WfdEvent::IdrRequest);
                } else {
                    debug!(cseq = ?cseq, "-> 200 OK (sink GET_PARAMETER)");
                }
                Ok(false)
            }
            "SET_PARAMETER" => {
                let resp = response(cseq, 200, "OK", &[], "");
                self.write_msg(write, &resp).await?;
                debug!(cseq = ?cseq, "-> 200 OK (sink SET_PARAMETER)");
                Ok(false)
            }
            "PAUSE" => {
                let resp = response(cseq, 200, "OK", &[], "");
                self.write_msg(write, &resp).await?;
                debug!(cseq = ?cseq, "-> 200 OK (PAUSE)");
                Ok(false)
            }
            "TEARDOWN" => {
                let resp = response(cseq, 200, "OK", &[], "");
                let _ = self.write_msg(write, &resp).await;
                info!("sink sent TEARDOWN");
                Ok(true)
            }
            other => {
                let resp = response(cseq, 501, "Not Implemented", &[], "");
                let _ = self.write_msg(write, &resp).await;
                warn!(method = other, "unsupported RTSP method from sink; replied 501");
                Ok(false)
            }
        }
    }
}

/// Parse the destination RTP port pair from a SETUP Transport header.
/// Accepts `client_port=40000-40001`, `client-port=...` and `rtp-port0=...`.
pub fn parse_transport_ports(header: &str) -> Option<(u16, u16)> {
    for part in header.split(|c| c == ';' || c == ',') {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key == "client_port" || key == "client-port" || key == "rtp-port0" {
            let mut ports = value.trim().split('-');
            let p0: u16 = ports.next()?.trim().parse().ok()?;
            let p1: u16 = ports
                .next()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if p0 != 0 {
                return Some((p0, p1));
            }
        }
    }
    None
}

fn make_session_id(peer: SocketAddr) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in std::process::id()
        .to_le_bytes()
        .into_iter()
        .chain(nanos.to_le_bytes())
        .chain(peer.port().to_le_bytes())
    {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:08X}", (hash as u32) & 0x7fff_ffff)
}

fn sleep_until_opt(deadline: Option<Instant>) -> impl std::future::Future<Output = ()> {
    async move {
        match deadline {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending::<()>().await,
        }
    }
}

/// Drive a WFD RTSP session on an accepted sink connection until teardown,
/// disconnect, protocol error or keep-alive timeout. `WfdEvent` reports media
/// start, IDR requests and session end to the orchestrator.
pub async fn serve_wfd_session(
    stream: TcpStream,
    events: mpsc::UnboundedSender<WfdEvent>,
    mut selection_rx: oneshot::Receiver<Result<SelectedFormats, ()>>,
) {
    let peer = match stream.peer_addr() {
        Ok(a) => a,
        Err(e) => {
            let _ = events.send(WfdEvent::Ended {
                error: Some(format!("accepted sink socket has no peer address: {e}")),
            });
            return;
        }
    };
    let local = stream.local_addr().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], DEFAULT_CONTROL_PORT)));
    let _ = stream.set_nodelay(true);
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let mut session = Session::new(peer, local, events.clone());
    info!(peer = %peer, local = %local, "sink connected on RTSP control channel");

    // Give the sink a brief moment before the source sends M1, matching the
    // behaviour that works with Fire TV.
    tokio::time::sleep(Duration::from_millis(300)).await;
    if let Err(e) = session.send_m1(&mut write_half).await {
        let _ = events.send(WfdEvent::Ended { error: Some(e) });
        return;
    }

    let mut inbuf = BytesMut::with_capacity(4096);
    let mut error: Option<String> = None;
    let mut clean_end = false;

    'outer: loop {
        if session.phase == Phase::Streaming {
            // During streaming the keep-alive timer is the only timer; the
            // quiet timeout is checked when it fires.
        }
        let wake = match (session.deadline, session.keepalive_next) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        tokio::select! {
            res = &mut selection_rx, if session.phase == Phase::AwaitSelection => {
                match res {
                    Ok(Ok(selected)) => {
                        session.selected = Some(selected);
                        if let Err(e) = session.send_m4(&mut write_half).await {
                            error = Some(e);
                            break 'outer;
                        }
                    }
                    Ok(Err(())) | Err(_) => {
                        info!("mode selection cancelled; closing sink connection");
                        clean_end = true;
                        break 'outer;
                    }
                }
            }
            res = read_half.read_buf(&mut inbuf) => {
                match res {
                    Ok(0) => {
                        // Peer closed the control connection. Before PLAY this
                        // is a failed handshake; while streaming it is the sink
                        // leaving mirroring mode.
                        if session.phase == Phase::Streaming {
                            info!("sink closed RTSP control connection");
                            clean_end = true;
                        } else {
                            error = Some(format!("sink closed RTSP connection during handshake (phase {:?})", session.phase));
                        }
                        break 'outer;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error = Some(format!("RTSP socket read error: {e}"));
                        break 'outer;
                    }
                }
                loop {
                    match parse_message(&mut inbuf) {
                        Ok(Some(msg)) => {
                            match session.handle_message(&mut write_half, msg).await {
                                Ok(true) => {
                                    clean_end = true;
                                    break 'outer;
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    error = Some(e);
                                    break 'outer;
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            error = Some(format!("invalid RTSP message from sink: {e}"));
                            break 'outer;
                        }
                    }
                }
            }
            _ = sleep_until_opt(wake) => {
                let now = Instant::now();
                if session.phase == Phase::Streaming {
                    let quiet = now.saturating_duration_since(session.last_rx);
                    if quiet >= SINK_QUIET_TIMEOUT {
                        error = Some(format!(
                            "keep-alive timeout: no message from sink for {} s",
                            quiet.as_secs()
                        ));
                        break 'outer;
                    }
                    if session.keepalive_next.is_some_and(|t| now >= t) {
                        let cseq = session.alloc_cseq();
                        let session_hdr = session.session_id.clone();
                        let msg = request(
                            "GET_PARAMETER",
                            "rtsp://localhost/wfd1.0",
                            cseq,
                            &[("Session", session_hdr.as_str())],
                            "",
                        );
                        if let Err(e) = session.write_msg(&mut write_half, &msg).await {
                            error = Some(e);
                            break 'outer;
                        }
                        debug!(cseq, "-> M16 GET_PARAMETER (keep-alive)");
                        session.keepalive_next = Some(now + KEEPALIVE_INTERVAL);
                    }
                    // Recompute deadline so the select future can be re-armed.
                } else if session.deadline.is_some_and(|d| now >= d) {
                    error = Some(format!("WFD handshake timed out (phase {:?})", session.phase));
                    break 'outer;
                }
            }
        }
    }

    if clean_end {
        let _ = events.send(WfdEvent::Ended { error: None });
    } else {
        if let Some(ref e) = error {
            warn!("RTSP session ended with error: {e}");
        }
        let _ = events.send(WfdEvent::Ended { error });
    }
}

/// Bind the standard WFD control listener. The orchestrator binds this before
/// activating P2P so the sink can connect as soon as it has a DHCP lease.
pub async fn bind_control_listener(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(("0.0.0.0", port)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wfd::params::Mode;
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    const SINK_M3_BODY: &str = "wfd_client_rtp_ports: RTP/AVP/UDP;unicast 40000 0 mode=play\r\n\
wfd_video_formats: 28 00 01 02 000000C0 00000000 00000000 00 0000 0000 00 none none\r\n\
wfd_audio_codecs: AAC 00000003 00, LPCM 0000000F 00\r\n";

    struct FakeSink {
        stream: TcpStream,
        buf: BytesMut,
    }

    impl FakeSink {
        fn new(stream: TcpStream) -> Self {
            Self { stream, buf: BytesMut::new() }
        }

        async fn send(&mut self, msg: RtspMessage) {
            self.stream.write_all(&msg.encode()).await.unwrap();
        }

        async fn recv(&mut self) -> RtspMessage {
            loop {
                match parse_message(&mut self.buf) {
                    Ok(Some(m)) => return m,
                    Ok(None) => {}
                    Err(e) => panic!("fake sink parse error: {e}"),
                }
                let n = self.stream.read_buf(&mut self.buf).await.unwrap();
                assert!(n > 0, "source closed connection unexpectedly");
            }
        }

        async fn expect_request(&mut self, method: &str) -> RtspMessage {
            let msg = self.recv().await;
            assert!(msg.is_request(), "expected request, got {msg:?}");
            assert_eq!(msg.method(), Some(method));
            msg
        }
    }

    async fn spawn_session() -> (
        FakeSink,
        mpsc::UnboundedReceiver<WfdEvent>,
        oneshot::Sender<Result<SelectedFormats, ()>>,
    ) {
        let listener = TcpListener::bind(("127.0.0.1", 14300 + (std::process::id() % 1000) as u16)).await;
        let listener = match listener {
            Ok(l) => l,
            Err(_) => TcpListener::bind(("127.0.0.1", 0)).await.unwrap(),
        };
        let addr = listener.local_addr().unwrap();
        let connect = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let client = FakeSink::new(connect.await.unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        let (sel_tx, sel_rx) = oneshot::channel();
        tokio::spawn(serve_wfd_session(server_stream, tx, sel_rx));
        (client, rx, sel_tx)
    }

    async fn do_m1_m2(sink: &mut FakeSink) {
        let m1 = sink.expect_request("OPTIONS").await;
        assert_eq!(m1.url(), Some("*"));
        assert_eq!(m1.header("Require"), Some(WFD_PUBLIC));
        let cseq = m1.cseq().unwrap();
        sink.send(response(Some(cseq), 200, "OK", &[("Public", WFD_PUBLIC)], "")).await;
        sink.send(request("OPTIONS", "rtsp://localhost/wfd1.0", 2, &[("Require", WFD_PUBLIC)], "")).await;
        let m2_resp = sink.recv().await;
        assert!(m2_resp.is_response());
        assert_eq!(m2_resp.status(), Some(200));
        assert_eq!(m2_resp.cseq(), Some(2));
        assert!(m2_resp.header("Public").unwrap().contains(WFD_PUBLIC));
    }

    async fn negotiate_and_play(
        sink: &mut FakeSink,
        rx: &mut mpsc::UnboundedReceiver<WfdEvent>,
        sel_tx: oneshot::Sender<Result<SelectedFormats, ()>>,
    ) -> String {
        do_m1_m2(sink).await;
        let m3 = sink.expect_request("GET_PARAMETER").await;
        assert_eq!(m3.header("Content-Type"), Some("text/parameters"));
        assert!(m3.body_str().contains("wfd_client_rtp_ports"));
        let m3_cseq = m3.cseq().unwrap();
        sink.send(response(Some(m3_cseq), 200, "OK", &[("Content-Type", "text/parameters")], SINK_M3_BODY)).await;

        let params = match rx.recv().await.unwrap() {
            WfdEvent::Capabilities(p) => p,
            other => panic!("expected Capabilities event, got {other:?}"),
        };
        assert_eq!(params.supported_modes(), vec![Mode::P720_60, Mode::P1080_30]);
        let selected = params.select(Mode::P720_60, true).unwrap();
        sel_tx.send(Ok(selected)).unwrap();

        let m4 = sink.expect_request("SET_PARAMETER").await;
        let m4_body = m4.body_str();
        assert!(m4_body.contains(
            "wfd_video_formats: 00 00 01 02 00000040 00000000 00000000 00 0000 0000 00 none none"
        ), "unexpected M4 body: {m4_body}");
        assert!(m4_body.contains("wfd_audio_codecs: AAC 00000001 00"));
        assert!(m4_body.contains("rtsp://127.0.0.1:"));
        assert!(m4_body.contains("/wfd1.0/streamid=0 none"));
        assert!(m4_body.contains("unicast 40000 0 mode=play"));
        let m4_cseq = m4.cseq().unwrap();
        sink.send(response(Some(m4_cseq), 200, "OK", &[], "")).await;

        let m5 = sink.expect_request("SET_PARAMETER").await;
        assert!(m5.body_str().contains("wfd_trigger_method: SETUP"));
        let m5_cseq = m5.cseq().unwrap();
        sink.send(response(Some(m5_cseq), 200, "OK", &[], "")).await;

        sink.send(request(
            "SETUP",
            "rtsp://localhost/wfd1.0/streamid=0",
            10,
            &[("Transport", "RTP/AVP/UDP;unicast;client_port=40000-40001")],
            "",
        )).await;
        let setup_resp = sink.recv().await;
        assert_eq!(setup_resp.status(), Some(200));
        assert_eq!(setup_resp.cseq(), Some(10));
        let session_hdr = setup_resp.header("Session").expect("Session header").to_string();
        assert!(session_hdr.contains("timeout=30"));
        assert!(setup_resp.header("Transport").unwrap().contains("client_port=40000-40001"));

        sink.send(request(
            "PLAY",
            "rtsp://localhost/wfd1.0/streamid=0",
            11,
            &[("Session", &session_hdr)],
            "",
        )).await;
        let play_resp = sink.recv().await;
        assert_eq!(play_resp.status(), Some(200));
        assert_eq!(play_resp.cseq(), Some(11));

        match rx.recv().await.unwrap() {
            WfdEvent::Play(info) => {
                assert_eq!(info.sink_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
                assert_eq!(info.local_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
                assert_eq!(info.rtp_port, 40000);
                assert_eq!(info.selected.mode, Mode::P720_60);
                assert!(info.selected.audio.is_some());
            }
            other => panic!("expected Play event, got {other:?}"),
        }
        session_hdr
    }

    #[tokio::test]
    async fn full_handshake_stream_idr_teardown() {
        let (mut sink, mut rx, sel_tx) = spawn_session().await;
        let session_hdr = negotiate_and_play(&mut sink, &mut rx, sel_tx).await;

        sink.send(request("GET_PARAMETER", "rtsp://localhost/wfd1.0", 12, &[], "wfd_idr_request\r\n")).await;
        let idr_resp = sink.recv().await;
        assert_eq!(idr_resp.status(), Some(200));
        assert_eq!(idr_resp.cseq(), Some(12));
        assert!(matches!(rx.recv().await.unwrap(), WfdEvent::IdrRequest));

        sink.send(request("TEARDOWN", "rtsp://localhost/wfd1.0", 13, &[("Session", &session_hdr)], "")).await;
        let td_resp = sink.recv().await;
        assert_eq!(td_resp.status(), Some(200));
        assert_eq!(td_resp.cseq(), Some(13));
        match rx.recv().await.unwrap() {
            WfdEvent::Ended { error } => assert!(error.is_none()),
            other => panic!("expected Ended, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn accepts_sink_m2_before_m1_response() {
        let (mut sink, mut rx, _sel_tx) = spawn_session().await;
        let m1 = sink.expect_request("OPTIONS").await;
        let m1_cseq = m1.cseq().unwrap();
        // Sink asks OPTIONS first, then answers M1.
        sink.send(request("OPTIONS", "rtsp://localhost/wfd1.0", 2, &[], "")).await;
        let m2_resp = sink.recv().await;
        assert_eq!(m2_resp.status(), Some(200));
        sink.send(response(Some(m1_cseq), 200, "OK", &[], "")).await;
        // Now the source must send M3.
        let m3 = sink.expect_request("GET_PARAMETER").await;
        assert!(m3.body_str().contains("wfd_video_formats"));
        drop(sink);
        // Dropping the sink during handshake produces an error event.
        let ended = loop {
            match rx.recv().await.unwrap() {
                WfdEvent::Ended { error } => break error,
                _ => {}
            }
        };
        assert!(ended.is_some());
    }

    #[tokio::test]
    async fn rejects_m4_error_status() {
        let (mut sink, mut rx, sel_tx) = spawn_session().await;
        do_m1_m2(&mut sink).await;
        let m3 = sink.expect_request("GET_PARAMETER").await;
        sink.send(response(m3.cseq(), 200, "OK", &[("Content-Type", "text/parameters")], SINK_M3_BODY)).await;
        let params = match rx.recv().await.unwrap() {
            WfdEvent::Capabilities(p) => p,
            other => panic!("expected Capabilities, got {other:?}"),
        };
        sel_tx.send(Ok(params.select(Mode::P720_60, true).unwrap())).unwrap();
        let m4 = sink.expect_request("SET_PARAMETER").await;
        sink.send(response(m4.cseq(), 457, "Invalid Range", &[], "")).await;
        let ended = loop {
            match rx.recv().await.unwrap() {
                WfdEvent::Ended { error } => break error,
                _ => {}
            }
        };
        let msg = ended.expect("error expected");
        assert!(msg.contains("M4") || msg.contains("457"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn sink_disconnect_while_streaming_is_clean_end() {
        let (mut sink, mut rx, sel_tx) = spawn_session().await;
        let _ = negotiate_and_play(&mut sink, &mut rx, sel_tx).await;
        drop(sink);
        match rx.recv().await.unwrap() {
            WfdEvent::Ended { error } => assert!(error.is_none()),
            other => panic!("expected Ended, got {other:?}"),
        }
    }

    #[test]
    fn parses_transport_ports_variants() {
        assert_eq!(
            parse_transport_ports("RTP/AVP/UDP;unicast;client_port=40000-40001"),
            Some((40000, 40001))
        );
        assert_eq!(
            parse_transport_ports("RTP/AVP/UDP;unicast;client-port=35000-35001;mode=play"),
            Some((35000, 35001))
        );
        assert_eq!(
            parse_transport_ports("RTP/AVP/UDP;unicast;rtp-port0=50000;rtp-port1=0"),
            Some((50000, 0))
        );
        assert_eq!(parse_transport_ports("RTP/AVP/UDP;unicast"), None);
        assert_eq!(parse_transport_ports("client_port=0-1"), None);
    }

    #[test]
    fn session_id_is_short_and_hex() {
        let peer: SocketAddr = (Ipv4Addr::new(192, 168, 49, 2), 50000).into();
        let id = make_session_id(peer);
        assert!(id.len() <= 15);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
