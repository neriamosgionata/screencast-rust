//! Minimal RTSP/1.0 message framing for the WFD control channel.
//!
//! WFD uses a small RTSP profile over TCP: `OPTIONS`, `GET_PARAMETER`,
//! `SET_PARAMETER`, `SETUP`, `PLAY`, `PAUSE`, `TEARDOWN`. Bodies are plain
//! text (`text/parameters`) with an explicit `Content-Length`. Both directions
//! send requests on the same TCP connection, so the parser must handle
//! requests and responses symmetrically.

use bytes::BytesMut;

pub const WFD_PUBLIC: &str = "org.wfa.wfd1.0";
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_BODY_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RtspParseError {
    #[error("RTSP header exceeded {MAX_HEADER_BYTES} bytes without terminator")]
    HeaderTooLarge,
    #[error("RTSP body exceeds maximum size ({MAX_BODY_BYTES} bytes)")]
    BodyTooLarge,
    #[error("invalid Content-Length value: {0}")]
    InvalidContentLength(String),
    #[error("malformed RTSP start line: {0}")]
    MalformedStartLine(String),
    #[error("invalid RTSP status code: {0}")]
    InvalidStatus(String),
    #[error("RTSP message is not valid UTF-8 in headers")]
    InvalidEncoding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtspStart {
    Request { method: String, url: String },
    Response { status: u16, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspMessage {
    pub start: RtspStart,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[allow(dead_code)]
impl RtspMessage {
    pub fn request(method: &str, url: &str) -> Self {
        RtspMessage {
            start: RtspStart::Request {
                method: method.to_string(),
                url: url.to_string(),
            },
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn response(status: u16, reason: &str) -> Self {
        RtspMessage {
            start: RtspStart::Response {
                status,
                reason: reason.to_string(),
            },
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn is_request(&self) -> bool {
        matches!(self.start, RtspStart::Request { .. })
    }

    pub fn is_response(&self) -> bool {
        matches!(self.start, RtspStart::Response { .. })
    }

    pub fn method(&self) -> Option<&str> {
        match &self.start {
            RtspStart::Request { method, .. } => Some(method),
            _ => None,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match &self.start {
            RtspStart::Request { url, .. } => Some(url),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match &self.start {
            RtspStart::Response { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn cseq(&self) -> Option<u32> {
        self.header("CSeq")?.trim().parse().ok()
    }

    pub fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn set_header(&mut self, name: &str, value: &str) {
        if let Some(entry) = self
            .headers
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            entry.1 = value.to_string();
        } else {
            self.headers.push((name.to_string(), value.to_string()));
        }
    }

    /// Serialize to wire bytes, always emitting CSeq and Content-Length when
    /// there is a body.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256 + self.body.len());
        match &self.start {
            RtspStart::Request { method, url } => {
                out.extend_from_slice(format!("{method} {url} RTSP/1.0\r\n").as_bytes());
            }
            RtspStart::Response { status, reason } => {
                out.extend_from_slice(format!("RTSP/1.0 {status} {reason}\r\n").as_bytes());
            }
        }
        for (k, v) in &self.headers {
            if self.body.is_empty()
                && (k.eq_ignore_ascii_case("Content-Length")
                    || k.eq_ignore_ascii_case("Content-Type"))
            {
                continue;
            }
            if !self.body.is_empty() && k.eq_ignore_ascii_case("Content-Length") {
                continue;
            }
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        if !self.body.is_empty() && self.header("Content-Length").is_none() {
            out.extend_from_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        out
    }
}

/// Convenience: build a request with CSeq, headers and an optional body.
pub fn request(method: &str, url: &str, cseq: u32, headers: &[(&str, &str)], body: &str) -> RtspMessage {
    let mut msg = RtspMessage::request(method, url);
    msg.set_header("CSeq", &cseq.to_string());
    for (k, v) in headers {
        msg.set_header(k, v);
    }
    if !body.is_empty() {
        msg.body = body.as_bytes().to_vec();
    }
    msg
}

/// Convenience: build a response with CSeq, headers and an optional body.
pub fn response(
    cseq: Option<u32>,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> RtspMessage {
    let mut msg = RtspMessage::response(status, reason);
    if let Some(cseq) = cseq {
        msg.set_header("CSeq", &cseq.to_string());
    }
    for (k, v) in headers {
        msg.set_header(k, v);
    }
    if !body.is_empty() {
        msg.body = body.as_bytes().to_vec();
    }
    msg
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((pos, 4));
    }
    if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
        return Some((pos, 2));
    }
    None
}

/// Try to parse one complete message from the front of `buf`. On success
/// the consumed bytes are removed. Returns `Ok(None)` when more data is
/// needed.
pub fn parse_message(buf: &mut BytesMut) -> Result<Option<RtspMessage>, RtspParseError> {
    let Some((header_end, terminator_len)) = find_header_end(buf) else {
        if buf.len() > MAX_HEADER_BYTES {
            return Err(RtspParseError::HeaderTooLarge);
        }
        return Ok(None);
    };
    if header_end > MAX_HEADER_BYTES {
        return Err(RtspParseError::HeaderTooLarge);
    }
    let header_bytes = &buf[..header_end];
    let head = std::str::from_utf8(header_bytes).map_err(|_| RtspParseError::InvalidEncoding)?;
    let mut lines = head.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let start_line = lines.next().unwrap_or("").trim();
    if start_line.is_empty() {
        return Err(RtspParseError::MalformedStartLine(start_line.to_string()));
    }

    let start = if let Some(rest) = start_line.strip_prefix("RTSP/") {
        let mut parts = rest.splitn(3, ' ');
        let _version = parts.next().unwrap_or("");
        let code = parts.next().unwrap_or("").trim();
        let status: u16 = code
            .parse()
            .map_err(|_| RtspParseError::InvalidStatus(start_line.to_string()))?;
        let reason = parts.next().unwrap_or("").trim().to_string();
        RtspStart::Response { status, reason }
    } else {
        let mut parts = start_line.split_whitespace();
        let method = parts
            .next()
            .ok_or_else(|| RtspParseError::MalformedStartLine(start_line.to_string()))?;
        let url = parts
            .next()
            .ok_or_else(|| RtspParseError::MalformedStartLine(start_line.to_string()))?;
        let version = parts.next().unwrap_or("RTSP/1.0");
        if !version.starts_with("RTSP/") {
            return Err(RtspParseError::MalformedStartLine(start_line.to_string()));
        }
        RtspStart::Request {
            method: method.to_string(),
            url: url.to_string(),
        }
    };

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let value = v.trim();
            if key.eq_ignore_ascii_case("Content-Length") {
                content_length = value
                    .parse::<usize>()
                    .map_err(|_| RtspParseError::InvalidContentLength(value.to_string()))?;
                if content_length > MAX_BODY_BYTES {
                    return Err(RtspParseError::BodyTooLarge);
                }
            }
            headers.push((key.to_string(), value.to_string()));
        }
    }

    let header_total = header_end + terminator_len;
    let message_total = header_total + content_length;
    if buf.len() < message_total {
        // Guard against a bogus declared length that would never arrive.
        if content_length > MAX_BODY_BYTES {
            return Err(RtspParseError::BodyTooLarge);
        }
        return Ok(None);
    }
    let frame = buf.split_to(message_total);
    let body = frame[header_total..].to_vec();
    Ok(Some(RtspMessage {
        start,
        headers,
        body,
    }))
}

/// Parse a single complete message from a byte slice (test helper and
/// simple synchronous parsing).
#[cfg(test)]
pub fn parse_one(raw: &[u8]) -> Result<RtspMessage, RtspParseError> {
    let mut buf = BytesMut::from(raw);
    match parse_message(&mut buf)? {
        Some(msg) => Ok(msg),
        None => Err(RtspParseError::MalformedStartLine("incomplete message".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_parses_request_with_body() {
        let raw = request(
            "SET_PARAMETER",
            "rtsp://localhost/wfd1.0",
            4,
            &[("Content-Type", "text/parameters")],
            "wfd_trigger_method: SETUP\r\n",
        )
        .encode();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.starts_with("SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\n"));
        assert!(text.contains("CSeq: 4\r\n"));
        assert!(text.contains("Content-Type: text/parameters\r\n"));
        assert!(text.contains("Content-Length: 27\r\n"));
        assert!(text.ends_with("\r\n\r\nwfd_trigger_method: SETUP\r\n"));

        let msg = parse_one(&raw).unwrap();
        assert_eq!(msg.method(), Some("SET_PARAMETER"));
        assert_eq!(msg.cseq(), Some(4));
        assert_eq!(msg.body_str(), "wfd_trigger_method: SETUP\r\n");
    }

    #[test]
    fn encodes_and_parses_response_with_body() {
        let raw = response(
            Some(3),
            200,
            "OK",
            &[("Content-Type", "text/parameters")],
            "wfd_client_rtp_ports: RTP/AVP/UDP;unicast 40000 40001 mode=play\r\n",
        )
        .encode();
        let msg = parse_one(&raw).unwrap();
        assert!(msg.is_response());
        assert_eq!(msg.status(), Some(200));
        assert_eq!(msg.cseq(), Some(3));
        assert!(msg.body_str().contains("unicast 40000 40001"));
    }

    #[test]
    fn parses_partial_frames_incrementally() {
        let raw = request("OPTIONS", "*", 1, &[("Require", WFD_PUBLIC)], "").encode();
        let mut buf = BytesMut::new();
        for byte in raw[..raw.len() - 1].iter() {
            buf.extend_from_slice(&[*byte]);
            assert!(parse_message(&mut buf).unwrap().is_none());
        }
        buf.extend_from_slice(&[*raw.last().unwrap()]);
        let msg = parse_message(&mut buf).unwrap().unwrap();
        assert_eq!(msg.method(), Some("OPTIONS"));
        assert_eq!(msg.url(), Some("*"));
        assert_eq!(msg.cseq(), Some(1));
        assert_eq!(msg.header("Require"), Some(WFD_PUBLIC));
        assert!(buf.is_empty());
    }

    #[test]
    fn parses_two_messages_back_to_back() {
        let first = response(Some(1), 200, "OK", &[], "").encode();
        let second = response(Some(2), 200, "OK", &[("Content-Type", "text/parameters")], "a: b\r\n").encode();
        let mut buf = BytesMut::from(&[first.as_slice(), second.as_slice()].concat()[..]);
        let a = parse_message(&mut buf).unwrap().unwrap();
        let b = parse_message(&mut buf).unwrap().unwrap();
        assert_eq!(a.cseq(), Some(1));
        assert_eq!(b.cseq(), Some(2));
        assert_eq!(b.body_str(), "a: b\r\n");
        assert!(parse_message(&mut buf).unwrap().is_none());
    }

    #[test]
    fn accepts_lf_only_terminators() {
        let raw = b"RTSP/1.0 200 OK\nCSeq: 7\n\n";
        let msg = parse_one(raw).unwrap();
        assert_eq!(msg.status(), Some(200));
        assert_eq!(msg.cseq(), Some(7));
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let raw = b"RTSP/1.0 200 OK\r\ncseq: 9\r\nSESSION: abc123;timeout=30\r\n\r\n";
        let msg = parse_one(raw).unwrap();
        assert_eq!(msg.cseq(), Some(9));
        assert_eq!(msg.header("Session"), Some("abc123;timeout=30"));
    }

    #[test]
    fn rejects_oversized_header_and_body() {
        let mut buf = BytesMut::from(&b"OPTIONS * RTSP/1.0\r\nX: "[..]);
        buf.extend_from_slice(&vec![b'a'; MAX_HEADER_BYTES + 10]);
        assert_eq!(parse_message(&mut buf).unwrap_err(), RtspParseError::HeaderTooLarge);

        let raw = format!("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1);
        let mut buf = BytesMut::from(raw.as_bytes());
        assert_eq!(parse_message(&mut buf).unwrap_err(), RtspParseError::BodyTooLarge);
    }

    #[test]
    fn rejects_bad_start_lines() {
        assert!(parse_one(b"RTSP/1.0 xyz OK\r\n\r\n").is_err());
        assert!(parse_one(b"garbage\r\n\r\n").is_err());
    }
}
