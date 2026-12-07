use std::{
    collections::HashSet,
    io,
    net::SocketAddr,
    pin::Pin,
    str,
    task::{Context, Poll, Waker},
    time::Duration,
};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::{
    ProxyRequest, StatsContext, TcpSession, TcpTrait, UserContext,
    error::SError,
    msgs::socks5::{AddrOrDomain, SocksAddr},
    utils::{
        dual_socket::to_ipv4_mapped,
        log::{REQ_ID, fetch_add_req_cnt},
        replay_stream::ReplayStream,
    },
};

const MAX_HEADER: usize = 32 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const REJECT_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const REJECT_DRAIN_IDLE: Duration = Duration::from_millis(100);
const BAD_REQUEST: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const REQUEST_TIMEOUT: &[u8] =
    b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HEADER_TOO_LARGE: &[u8] = b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
#[derive(Clone, Debug)]
pub struct ProxyBasicAuth {
    pub username: String,
    pub password: String,
}

#[derive(Clone, Default)]
pub struct HttpProxyServer {
    users: Vec<ProxyBasicAuth>,
}

impl HttpProxyServer {
    pub fn new() -> Self {
        Self { users: Vec::new() }
    }

    pub fn with_users(users: Vec<ProxyBasicAuth>) -> Self {
        Self { users }
    }

    pub fn auth_enabled(&self) -> bool {
        !self.users.is_empty()
    }

    pub async fn accept_stream<S>(&self, mut stream: S) -> Result<ProxyRequest, SError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static + TcpTrait,
    {
        let src_addr = stream.peer_addr().map(to_ipv4_mapped);
        let (header, remain) = match Self::read_header(&mut stream, HEADER_READ_TIMEOUT).await {
            Ok(parts) => parts,
            Err(ReadHeaderError::TooLarge) => {
                let _ = write_http_status(&mut stream, HEADER_TOO_LARGE).await;
                return Err(SError::SocksError("http header too large".into()));
            }
            Err(ReadHeaderError::TimedOut) => {
                let _ = write_http_status(&mut stream, REQUEST_TIMEOUT).await;
                return Err(SError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out reading http header",
                )));
            }
            Err(ReadHeaderError::Error(err)) => return Err(err),
        };

        let (request_line, header_lines) = match head_lines(&header) {
            Ok(parsed) => parsed,
            Err(err) => {
                let _ = write_http_status(&mut stream, BAD_REQUEST).await;
                return Err(err);
            }
        };

        let (method, target, version) = match parse_request_line(request_line) {
            Ok(parsed) => parsed,
            Err(err) => {
                let _ = write_http_status(&mut stream, BAD_REQUEST).await;
                return Err(err);
            }
        };

        let username = if self.auth_enabled() {
            let Some(user) = check_proxy_basic_auth(&header_lines, &self.users) else {
                write_proxy_auth_required(&mut stream).await?;
                return Err(SError::SocksError("http proxy auth failed".into()));
            };
            tracing::Span::current().record("user", tracing::field::display(&user.username));
            tracing::debug!(
                event = "security:authentication_succeeded",
                "http proxy authentication succeeded"
            );
            user.username.clone()
        } else {
            String::new()
        };
        let user_context = UserContext {
            stats: Some(StatsContext {
                username,
                ..Default::default()
            }),
            req_id: REQ_ID.try_with(|id| *id).unwrap_or(fetch_add_req_cnt()),
            ..Default::default()
        };

        if method == "CONNECT" {
            let dst = match parse_connect_target(target) {
                Ok(dst) => dst,
                Err(err) => {
                    let _ = write_http_status(&mut stream, BAD_REQUEST).await;
                    return Err(err);
                }
            };

            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            stream.flush().await?;

            let stream = ReplayStream::new(remain, stream);

            return Ok(ProxyRequest::Tcp(TcpSession {
                stream: Box::new(stream),
                dst,
                src_addr,
                user_context,
            }));
        }

        if !matches!(method, "GET" | "HEAD") {
            let _ = write_http_status(
                &mut stream,
                b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET, HEAD, CONNECT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
            return Err(SError::SocksError("unsupported http method".into()));
        }

        if has_body_framing_header(&header_lines) || !remain.is_empty() {
            let _ = write_http_status(&mut stream, BAD_REQUEST).await;
            return Err(SError::SocksError(
                "request body is not supported on plain http proxy".into(),
            ));
        }

        let (dst, rewritten_header) =
            match rewrite_forward_request(method, target, version, &header_lines) {
                Ok(rewritten) => rewritten,
                Err(err) => {
                    let _ = write_http_status(&mut stream, BAD_REQUEST).await;
                    return Err(err);
                }
            };

        Ok(ProxyRequest::Tcp(TcpSession {
            stream: Box::new(HttpForwardStream::new(stream, rewritten_header)),
            dst,
            src_addr,
            user_context,
        }))
    }

    async fn read_header<S>(
        stream: &mut S,
        timeout: Duration,
    ) -> Result<(Vec<u8>, Vec<u8>), ReadHeaderError>
    where
        S: AsyncRead + Unpin,
    {
        tokio::time::timeout(timeout, Self::read_header_inner(stream))
            .await
            .map_err(|_| ReadHeaderError::TimedOut)?
    }

    async fn read_header_inner<S>(stream: &mut S) -> Result<(Vec<u8>, Vec<u8>), ReadHeaderError>
    where
        S: AsyncRead + Unpin,
    {
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 4096];
        let mut scanned = 0usize;

        loop {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| ReadHeaderError::Error(SError::Io(e)))?;
            if n == 0 {
                return Err(ReadHeaderError::Error(SError::SocksError(
                    "connection closed before http header completed".into(),
                )));
            }

            buf.extend_from_slice(&tmp[..n]);

            let search_start = scanned.saturating_sub(3);
            if let Some(rel) = find_header_end(&buf[search_start..]) {
                let end = search_start + rel;
                if end > MAX_HEADER {
                    return Err(ReadHeaderError::TooLarge);
                }
                let remain = buf.split_off(end);
                return Ok((buf, remain));
            }

            scanned = buf.len();
            if buf.len() >= MAX_HEADER {
                return Err(ReadHeaderError::TooLarge);
            }
        }
    }
}

#[derive(Debug)]
enum ReadHeaderError {
    TooLarge,
    TimedOut,
    Error(SError),
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn has_bare_line_break(buf: &[u8]) -> bool {
    for (i, &b) in buf.iter().enumerate() {
        if b == b'\r' && buf.get(i + 1) != Some(&b'\n') {
            return true;
        }
        if b == b'\n' && (i == 0 || buf[i - 1] != b'\r') {
            return true;
        }
    }
    false
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_valid_header_value_byte(b: u8) -> bool {
    b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80
}

fn split_header_line(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let colon = line.iter().position(|&b| b == b':')?;
    Some((&line[..colon], &line[colon + 1..]))
}

fn trim_http_ows(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&b| b != b' ' && b != b'\t')
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map(|i| i + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

fn head_lines(head: &[u8]) -> Result<(&[u8], Vec<&[u8]>), SError> {
    if has_bare_line_break(head) {
        return Err(SError::SocksError("bare line break in http header".into()));
    }
    let body = head
        .strip_suffix(b"\r\n\r\n")
        .ok_or_else(|| SError::SocksError("incomplete http header".into()))?;
    if body.is_empty() {
        return Err(SError::SocksError("empty http request".into()));
    }

    let mut lines = body
        .split(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    let request_line = lines
        .next()
        .filter(|l| !l.is_empty())
        .ok_or_else(|| SError::SocksError("empty http request line".into()))?;

    let mut header_lines = Vec::new();
    for line in lines {
        let Some((name, value)) = split_header_line(line) else {
            return Err(SError::SocksError("invalid http header line".into()));
        };
        if name.is_empty() || !name.iter().all(|&b| is_token_byte(b)) {
            return Err(SError::SocksError("invalid http header name".into()));
        }
        if !value.iter().all(|&b| is_valid_header_value_byte(b)) {
            return Err(SError::SocksError("invalid http header value".into()));
        }
        header_lines.push(line);
    }

    Ok((request_line, header_lines))
}

fn parse_request_line(line: &[u8]) -> Result<(&str, &str, &str), SError> {
    let line = str::from_utf8(line)
        .map_err(|_| SError::SocksError("invalid http request line encoding".into()))?;
    let mut parts = line.split(' ');
    let method = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SError::SocksError("invalid http request line".into()))?;
    let target = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SError::SocksError("invalid http request line".into()))?;
    let version = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SError::SocksError("invalid http request line".into()))?;
    if parts.next().is_some() {
        return Err(SError::SocksError(
            "extra fields in http request line".into(),
        ));
    }
    if !method.bytes().all(is_token_byte) {
        return Err(SError::SocksError("invalid http method".into()));
    }
    if target.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(SError::SocksError("invalid http request target".into()));
    }
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(SError::SocksError("unsupported http version".into()));
    }
    Ok((method, target, version))
}

fn check_proxy_basic_auth<'a>(
    header_lines: &[&[u8]],
    users: &'a [ProxyBasicAuth],
) -> Option<&'a ProxyBasicAuth> {
    let raw_value = find_header_value(header_lines, b"proxy-authorization")?;
    let value = str::from_utf8(raw_value).ok()?;
    if !value
        .as_bytes()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"basic "))
    {
        return None;
    }
    let encoded = value.get(6..)?.trim_matches([' ', '\t']);

    let decoded = STANDARD.decode(encoded).ok()?;
    let decoded = str::from_utf8(&decoded).ok()?;
    let (username, password) = decoded.split_once(':')?;

    users
        .iter()
        .find(|u| u.username == username && u.password == password)
}

fn has_body_framing_header(header_lines: &[&[u8]]) -> bool {
    header_lines.iter().any(|&line| {
        let Some((name, _)) = split_header_line(line) else {
            return false;
        };
        name.eq_ignore_ascii_case(b"content-length")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
    })
}

/// Rejects the request with a status line and then closes gracefully.
///
/// The peer is usually still uploading when we reject (e.g. a 100KB head hitting
/// [`MAX_HEADER`]). Dropping the socket with that data unread makes the kernel
/// answer with RST instead of FIN, and Windows discards the already-queued
/// response, so the client can end up reading nothing at all.
///
/// So half-close the write side first, then drain. That is best effort: reading
/// stops at EOF, on a read error, once nothing arrives for [`REJECT_DRAIN_IDLE`] or
/// after [`REJECT_DRAIN_TIMEOUT`]. If the peer still has data unread when we close,
/// the close is a reset instead of a FIN, and the queued response can be lost with
/// it. Waiting for the peer to close instead would be unbounded, which a rejection
/// path must not allow.
async fn write_http_status<S>(stream: &mut S, resp: &[u8]) -> Result<(), SError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream.write_all(resp).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    let mut sink = [0u8; 4096];
    let _ = tokio::time::timeout(REJECT_DRAIN_TIMEOUT, async {
        loop {
            match tokio::time::timeout(REJECT_DRAIN_IDLE, stream.read(&mut sink)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(_)) => {}
            }
        }
    })
    .await;
    Ok(())
}

/// Plain-HTTP forward stream: sends only the rewritten request head upstream,
/// closes without forwarding if the client sends follow-up bytes, and
/// tolerates legitimate client half-closes without interrupting the response.
///
/// Separate from [`ReplayStream`] on purpose: CONNECT paths (including the mixed
/// inbound) only replay a prefix, while this path has to police what the client
/// sends after the head.
struct HttpForwardStream<S> {
    inner: S,
    prefix: io::Cursor<Vec<u8>>,
    client_eof: bool,
    response_done: bool,
    read_waker: Option<Waker>,
}

impl<S> HttpForwardStream<S> {
    fn new(inner: S, rewritten_header: Vec<u8>) -> Self {
        Self {
            inner,
            prefix: io::Cursor::new(rewritten_header),
            client_eof: false,
            response_done: false,
            read_waker: None,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for HttpForwardStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let pos = this.prefix.position() as usize;
        let prefix = this.prefix.get_ref();
        if pos < prefix.len() {
            let unread = &prefix[pos..];
            let n = unread.len().min(buf.remaining());
            buf.put_slice(&unread[..n]);
            this.prefix.set_position((pos + n) as u64);
            if pos + n == this.prefix.get_ref().len() {
                this.prefix = io::Cursor::new(Vec::new());
            }
            return Poll::Ready(Ok(()));
        }

        if this.response_done {
            return Poll::Ready(Ok(()));
        }
        this.read_waker = Some(cx.waker().clone());
        if this.client_eof {
            // Deliberately not EOF: the response is still in flight, so the relay must keep
            // copying the other direction. We stay pending and poll_shutdown wakes us once
            // the response direction ends. That makes "the relay calls shutdown on this
            // stream when the upstream side finishes" a contract of this type — a relay that
            // only drops the stream after EOF would leave this read pending forever.
            return Poll::Pending;
        }

        let mut probe = [0u8; 1];
        let mut probe_buf = ReadBuf::new(&mut probe);
        match Pin::new(&mut this.inner).poll_read(cx, &mut probe_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) if probe_buf.filled().is_empty() => {
                this.client_eof = true;
                Poll::Pending
            }
            Poll::Ready(Ok(())) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected follow-up data on plain http proxy connection",
            ))),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for HttpForwardStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let res = Pin::new(&mut this.inner).poll_shutdown(cx);
        if matches!(res, Poll::Ready(Ok(()))) {
            this.response_done = true;
            if let Some(waker) = this.read_waker.take() {
                waker.wake();
            }
        }
        res
    }
}

impl<S: TcpTrait> TcpTrait for HttpForwardStream<S> {
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.inner.peer_addr()
    }
}

fn find_header_value<'a>(header_lines: &[&'a [u8]], name: &[u8]) -> Option<&'a [u8]> {
    for &line in header_lines {
        let Some((k, v)) = split_header_line(line) else {
            continue;
        };
        if k.eq_ignore_ascii_case(name) {
            return Some(trim_http_ows(v));
        }
    }
    None
}

async fn write_proxy_auth_required<S>(stream: &mut S) -> Result<(), SError>
where
    S: AsyncWrite + Unpin,
{
    let resp = concat!(
        "HTTP/1.1 407 Proxy Authentication Required\r\n",
        "Proxy-Authenticate: Basic realm=\"shadowquic\"\r\n",
        "Content-Length: 0\r\n",
        "Connection: close\r\n",
        "\r\n"
    );

    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

fn connection_tokens(header_lines: &[&[u8]]) -> HashSet<Vec<u8>> {
    let mut tokens = HashSet::new();
    for &line in header_lines {
        let Some((name, value)) = split_header_line(line) else {
            continue;
        };
        if !name.eq_ignore_ascii_case(b"connection") {
            continue;
        }
        for part in value.split(|&b| b == b',') {
            let trimmed = trim_http_ows(part);
            if !trimmed.is_empty() {
                tokens.insert(trimmed.to_ascii_lowercase());
            }
        }
    }
    tokens
}

fn is_static_hop_by_hop(lower_name: &[u8]) -> bool {
    matches!(
        lower_name,
        b"host"
            | b"proxy-connection"
            | b"connection"
            | b"keep-alive"
            | b"proxy-authenticate"
            | b"proxy-authorization"
            | b"te"
            | b"trailer"
            | b"upgrade"
    )
}

fn parse_port(port_str: &str) -> Result<u16, SError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SError::SocksError("invalid port".into()));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| SError::SocksError("invalid port".into()))?;
    if port == 0 {
        return Err(SError::SocksError("invalid port".into()));
    }
    Ok(port)
}

fn split_host_port(authority: &str, default_port: Option<u16>) -> Result<(String, u16), SError> {
    if authority.is_empty() || authority.contains('@') {
        return Err(SError::SocksError("invalid http authority".into()));
    }

    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| SError::SocksError("invalid ipv6 authority".into()))?;
        let host = &rest[..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(SError::SocksError("invalid ipv6 host".into()));
        }
        let remain = &rest[end + 1..];
        let port = if remain.is_empty() {
            default_port.ok_or_else(|| SError::SocksError("missing port".into()))?
        } else {
            let port_str = remain
                .strip_prefix(':')
                .ok_or_else(|| SError::SocksError("invalid ipv6 authority".into()))?;
            parse_port(port_str)?
        };
        return Ok((host.to_string(), port));
    }

    let (host, port) = match authority.split_once(':') {
        Some((host, port_str)) => {
            if port_str.contains(':') {
                return Err(SError::SocksError("invalid http authority".into()));
            }
            (host, parse_port(port_str)?)
        }
        None => {
            let port = default_port.ok_or_else(|| SError::SocksError("missing port".into()))?;
            (authority, port)
        }
    };

    if host.is_empty()
        || host.len() > 255
        || host.bytes().any(|b| {
            b <= 0x20 || b == 0x7f || matches!(b, b'[' | b']' | b'/' | b'?' | b'#' | b'\\' | b'@')
        })
    {
        return Err(SError::SocksError("invalid host".into()));
    }

    Ok((host.to_string(), port))
}

fn parse_connect_target(target: &str) -> Result<SocksAddr, SError> {
    let (host, port) = split_host_port(target, None)?;
    make_socks_addr(&host, port)
}

fn rewrite_forward_request(
    method: &str,
    target: &str,
    version: &str,
    header_lines: &[&[u8]],
) -> Result<(SocksAddr, Vec<u8>), SError> {
    let parsed = parse_absolute_http_uri(target)?;
    let dst = make_socks_addr(&parsed.host, parsed.port)?;

    let conn_tokens = connection_tokens(header_lines);
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(format!("{method} {} {version}\r\n", parsed.path_and_query).as_bytes());

    let is_ipv6 = parsed.host.parse::<std::net::Ipv6Addr>().is_ok();
    let host_header = if is_ipv6 {
        if parsed.port == 80 {
            format!("[{}]", parsed.host)
        } else {
            format!("[{}]:{}", parsed.host, parsed.port)
        }
    } else if parsed.port == 80 {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };

    for &line in header_lines {
        let Some((name, _)) = split_header_line(line) else {
            return Err(SError::SocksError("invalid http header line".into()));
        };
        let lower = name.to_ascii_lowercase();
        if is_static_hop_by_hop(&lower) || conn_tokens.contains(&lower) {
            continue;
        }
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }

    out.extend_from_slice(format!("Host: {host_header}\r\n").as_bytes());
    out.extend_from_slice(b"Connection: close\r\n");
    out.extend_from_slice(b"\r\n");

    Ok((dst, out))
}

#[derive(Debug)]
struct ParsedHttpUri {
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_absolute_http_uri(target: &str) -> Result<ParsedHttpUri, SError> {
    if !target
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
    {
        return Err(SError::SocksError(
            "only absolute http URI is supported".into(),
        ));
    }
    let rest = target
        .get(7..)
        .ok_or_else(|| SError::SocksError("only absolute http URI is supported".into()))?;
    let rest = match rest.find('#') {
        Some(idx) => &rest[..idx],
        None => rest,
    };

    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) if rest.as_bytes()[idx] == b'?' => (&rest[..idx], format!("/{}", &rest[idx..])),
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };

    let (host, port) = split_host_port(authority, Some(80))?;

    Ok(ParsedHttpUri {
        host,
        port,
        path_and_query,
    })
}

fn make_socks_addr(host: &str, port: u16) -> Result<SocksAddr, SError> {
    let addr = if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        AddrOrDomain::V4(v4.octets())
    } else if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        match v6.to_ipv4_mapped() {
            Some(v4) => AddrOrDomain::V4(v4.octets()),
            None => AddrOrDomain::V6(v6.octets()),
        }
    } else {
        if host.len() > 255 {
            return Err(SError::SocksError("host name too long".into()));
        }
        AddrOrDomain::Domain(host.as_bytes().to_vec().into())
    };

    Ok(SocksAddr { addr, port })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_users() -> Vec<ProxyBasicAuth> {
        vec![ProxyBasicAuth {
            username: "myuser".into(),
            password: "mypass".into(),
        }]
    }

    fn make_request(auth_header: &str) -> Vec<u8> {
        format!(
            "GET http://example.com/ HTTP/1.1\r\n\
             Host: example.com\r\n\
             {auth_header}\r\n\
             \r\n"
        )
        .into_bytes()
    }

    fn check_auth_bytes<'a>(req: &[u8], users: &'a [ProxyBasicAuth]) -> Option<&'a ProxyBasicAuth> {
        let (_, headers) = head_lines(req).unwrap();
        check_proxy_basic_auth(&headers, users)
    }

    #[test]
    fn basic_auth_standard_case() {
        let creds = STANDARD.encode(b"myuser:mypass");
        let req = make_request(&format!("Proxy-Authorization: Basic {creds}"));
        assert_eq!(
            check_auth_bytes(&req, &make_users()).unwrap().username,
            "myuser"
        );
    }

    #[test]
    fn basic_auth_lowercase() {
        let creds = STANDARD.encode(b"myuser:mypass");
        let req = make_request(&format!("Proxy-Authorization: basic {creds}"));
        assert_eq!(
            check_auth_bytes(&req, &make_users()).unwrap().username,
            "myuser"
        );
    }

    #[test]
    fn basic_auth_uppercase() {
        let creds = STANDARD.encode(b"myuser:mypass");
        let req = make_request(&format!("Proxy-Authorization: BASIC {creds}"));
        assert_eq!(
            check_auth_bytes(&req, &make_users()).unwrap().username,
            "myuser"
        );
    }

    #[test]
    fn basic_auth_mixed_case() {
        let creds = STANDARD.encode(b"myuser:mypass");
        let req = make_request(&format!("Proxy-Authorization: bAsIc {creds}"));
        assert_eq!(
            check_auth_bytes(&req, &make_users()).unwrap().username,
            "myuser"
        );
    }

    #[test]
    fn basic_auth_wrong_credentials() {
        let creds = STANDARD.encode(b"myuser:wrong");
        let req = make_request(&format!("Proxy-Authorization: Basic {creds}"));
        assert!(check_auth_bytes(&req, &make_users()).is_none());
    }

    #[test]
    fn basic_auth_no_header() {
        let req = make_request("X-Other: value");
        assert!(check_auth_bytes(&req, &make_users()).is_none());
    }

    #[test]
    fn basic_auth_unsupported_scheme() {
        let creds = STANDARD.encode(b"myuser:mypass");
        let req = make_request(&format!("Proxy-Authorization: Bearer {creds}"));
        assert!(check_auth_bytes(&req, &make_users()).is_none());
    }

    #[test]
    fn basic_auth_splits_at_first_colon() {
        let colon_user = vec![ProxyBasicAuth {
            username: "a:b".into(),
            password: "c".into(),
        }];
        let req = make_request("Proxy-Authorization: Basic YTpiOmM=");
        assert!(check_auth_bytes(&req, &colon_user).is_none());

        let colon_pass = vec![ProxyBasicAuth {
            username: "alice".into(),
            password: "s:cret".into(),
        }];
        let req = make_request("Proxy-Authorization: Basic YWxpY2U6czpjcmV0");
        assert_eq!(
            check_auth_bytes(&req, &colon_pass).unwrap().username,
            "alice"
        );
    }

    #[test]
    fn connection_named_and_static_hop_by_hop_headers_are_stripped() {
        let raw = b"GET http://example.com/a HTTP/1.1\r\n\
            Host: example.com\r\n\
            Connection: keep-alive, X-Hop\r\n\
            X-Hop: secret\r\n\
            X-Keep: ok\r\n\
            \r\n";
        let (req_line, headers) = head_lines(raw).unwrap();
        let (m, t, v) = parse_request_line(req_line).unwrap();
        let (_, rewritten) = rewrite_forward_request(m, t, v, &headers).unwrap();
        let text = str::from_utf8(&rewritten).unwrap();
        assert!(!text.contains("X-Hop"), "dynamic hop-by-hop leaked: {text}");
        assert!(text.contains("X-Keep: ok\r\n"));

        let raw_static = b"GET http://example.com/a HTTP/1.1\r\n\
            Host: example.com\r\n\
            TE: trailers\r\n\
            Trailer: Expires\r\n\
            Upgrade: websocket\r\n\
            X-Keep: ok\r\n\
            \r\n";
        let (req_line, headers) = head_lines(raw_static).unwrap();
        let (m, t, v) = parse_request_line(req_line).unwrap();
        let (_, rewritten) = rewrite_forward_request(m, t, v, &headers).unwrap();
        let text = str::from_utf8(&rewritten).unwrap();
        assert!(!text.contains("TE:"), "TE leaked: {text}");
        assert!(!text.contains("Trailer:"), "Trailer leaked: {text}");
        assert!(!text.contains("Upgrade:"), "Upgrade leaked: {text}");
        assert!(text.contains("X-Keep: ok\r\n"));
    }

    #[test]
    fn smuggling_and_malformed_requests_are_rejected() {
        assert!(
            head_lines(b"GET http://a/ HTTP/1.1\r\nX-Foo: 1\nHost: evil.example\r\n\r\n").is_err()
        );
        assert!(
            head_lines(b"GET http://a/ HTTP/1.1\r\nX-Foo: 1\rHost: evil.example\r\n\r\n").is_err()
        );
        assert!(parse_request_line(b"GET http://a/ HTTP/1.1 EXTRA").is_err());
        assert!(parse_request_line(b"GET\thttp://a/\tHTTP/1.1").is_err());
        assert!(parse_request_line(b"GET http://a/ HTTP/2.0").is_err());
        assert!(head_lines(b"GET http://a/ HTTP/1.1\r\nX-Test: a\0b\r\n\r\n").is_err());
        assert!(head_lines(b"GET http://a/ HTTP/1.1\r\nX-Test : value\r\n\r\n").is_err());
    }

    #[test]
    fn non_utf8_header_bytes_are_preserved() {
        let mut raw =
            b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\nCookie: a=".to_vec();
        raw.extend_from_slice(&[0xc4, 0xe3, 0xba, 0xc3]); // GBK bytes
        raw.extend_from_slice(b"\r\n\r\n");

        let (req_line, headers) = head_lines(&raw).unwrap();
        let (m, t, v) = parse_request_line(req_line).unwrap();
        let (_, rewritten) = rewrite_forward_request(m, t, v, &headers).unwrap();
        let needle = b"Cookie: a=\xc4\xe3\xba\xc3\r\n";
        assert!(rewritten.windows(needle.len()).any(|w| w == needle));
    }

    #[test]
    fn uri_and_connect_target_edge_cases() {
        let parsed = parse_absolute_http_uri("http://example.com?q=1#frag").unwrap();
        assert_eq!(parsed.host, "example.com");
        assert_eq!(parsed.port, 80);
        assert_eq!(parsed.path_and_query, "/?q=1");

        let parsed = parse_absolute_http_uri("http://example.com#frag").unwrap();
        assert_eq!(parsed.host, "example.com");
        assert_eq!(parsed.port, 80);
        assert_eq!(parsed.path_and_query, "/");

        // Non-ASCII target must return Err without panicking on UTF-8 char boundary.
        assert!(parse_absolute_http_uri("你好世界").is_err());
        assert!(parse_absolute_http_uri("http:/中").is_err());

        // Non-numeric / signed / zero port
        assert!(parse_absolute_http_uri("http://example.com:abc/").is_err());
        assert!(parse_absolute_http_uri("http://example.com:+443/").is_err());
        assert!(parse_absolute_http_uri("http://example.com:0/").is_err());
        assert!(parse_connect_target("example.com:+443").is_err());
        assert!(parse_connect_target("example.com:0").is_err());

        // Bare IPv6, bracketed non-IPv6, stray brackets/path, userinfo
        assert!(parse_connect_target("2001:db8::1").is_err());
        assert!(parse_connect_target("[example.com]:80").is_err());
        assert!(parse_connect_target("example.com]:80").is_err());
        assert!(parse_connect_target("example.com/path:80").is_err());
        assert!(parse_connect_target("user@host:80").is_err());
        assert!(parse_absolute_http_uri("http://[example.com]/").is_err());
        assert!(parse_absolute_http_uri("http://user:pass@host/").is_err());

        let dst = parse_connect_target("[2001:db8::1]:443").unwrap();
        assert_eq!(dst.port, 443);
    }

    #[test]
    fn errors_do_not_echo_request_content() {
        let secret = "s3cr3t-userinfo-token";
        let cases = [
            parse_connect_target(&format!("{secret}@example.com:80")).unwrap_err(),
            parse_connect_target(&format!("[{secret}]:80")).unwrap_err(),
            parse_connect_target(&format!("{secret}:abc")).unwrap_err(),
            parse_absolute_http_uri(&format!("http://{secret}@example.com/")).unwrap_err(),
            parse_absolute_http_uri(&format!("ftp://{secret}/")).unwrap_err(),
            parse_request_line(format!("GET http://{secret}/ HTTP/2.0").as_bytes()).unwrap_err(),
            head_lines(
                format!("GET http://a/ HTTP/1.1\r\nX-Secret: {secret}\0\r\n\r\n").as_bytes(),
            )
            .unwrap_err(),
        ];
        for err in cases {
            let msg = err.to_string();
            assert!(!msg.contains(secret), "error echoed raw input: {msg}");
        }
    }

    #[tokio::test]
    async fn head_split_across_reads_and_max_header_enforced() {
        use tokio::io::duplex;

        // Capacity 1 forces every byte — including the `\r\n\r\n` terminator — across separate reads.
        let (mut client, mut server) = duplex(1);
        let raw = b"GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let writer = tokio::spawn(async move {
            for b in raw {
                client.write_all(&[*b]).await.unwrap();
            }
        });
        let (header, remain) = HttpProxyServer::read_header(&mut server, HEADER_READ_TIMEOUT)
            .await
            .unwrap();
        writer.await.unwrap();
        assert_eq!(header, raw);
        assert!(remain.is_empty());

        let (mut client, mut server) = duplex(128 * 1024);
        let writer = tokio::spawn(async move {
            let mut huge = b"GET http://example.com/ HTTP/1.1\r\nX-Pad: ".to_vec();
            huge.resize(100 * 1024, b'a');
            huge.extend_from_slice(b"\r\n\r\n");
            let _ = client.write_all(&huge).await;
        });
        let res = HttpProxyServer::read_header(&mut server, HEADER_READ_TIMEOUT).await;
        assert!(matches!(res, Err(ReadHeaderError::TooLarge)));
        drop(server);
        let _ = writer.await;
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_header_read_times_out() {
        use tokio::io::duplex;

        let (mut client, server) = duplex(256);
        client.write_all(b"GET http://example.com/").await.unwrap();
        let proxy = HttpProxyServer::new();
        let res = proxy.accept_stream(server).await;
        assert!(matches!(res, Err(SError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        assert!(
            resp.starts_with(b"HTTP/1.1 408 Request Timeout"),
            "expected 408 response, got: {:?}",
            String::from_utf8_lossy(&resp)
        );
    }
}
