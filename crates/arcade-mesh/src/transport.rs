//! Transports for a mesh link: plain TCP (u32 BE length + body) and WebSocket over TLS
//! (wss://host/mesh, one binary message per frame body, client-masked), as mesh/wsock.py.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

pub const MAX_FRAME: usize = 64 * 1024;
/// Largest frame taken in. We send at most MAX_FRAME (the protocol's limit), but old arcades
/// send their chunk words on link-up in 500-row "dx dn" frames of ~73 KB (the rows grew a
/// notes digest after the row count was chosen); refusing those dropped the link.
pub const MAX_INBOUND: usize = 256 * 1024;
pub const MAX_WS_MESSAGE: usize = 128 * 1024;

pub trait Transport: Send {
    fn send(&mut self, body: &[u8]) -> io::Result<()>;
    fn recv(&mut self) -> io::Result<Vec<u8>>;
    fn set_read_timeout(&mut self, d: Duration) -> io::Result<()>;
    fn describe(&self) -> String;
    /// Wait up to `d` for something to read, without consuming it (so a later recv never
    /// starts mid-frame). The read timeout is left at `d`; the caller sets it back.
    fn wait_readable(&mut self, d: Duration) -> io::Result<bool>;
}

fn peek_tcp(s: &TcpStream, d: Duration) -> io::Result<bool> {
    s.set_read_timeout(Some(d.max(Duration::from_millis(1))))?;
    match s.peek(&mut [0u8; 1]) {
        Ok(0) => Ok(true), // closed: let recv report it
        Ok(_) => Ok(true),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(false),
        Err(e) => Err(e),
    }
}

// ---------------- TCP ----------------

pub struct Tcp {
    pub stream: TcpStream,
    /// Bytes read but not yet taken as frames: the rest of a frame a read timeout cut short (it was lost before, and
    /// the next frame was read from its middle), and what came in while a send waited for room.
    inbuf: Vec<u8>,
}

/// Most bytes a send that is waiting for room takes in meanwhile. Two arcades writing to each other faster than either
/// read both blocked in their writes until the 10 s write timeout ended the link (the ThinkPad's links to the GX10,
/// 2026-11-30, every ~25 s until UDP took the sends over); reading while a write waits breaks that, up to this much.
const INBUF_MAX: usize = 8 * 1024 * 1024;
/// A send that moves no byte for this long fails (the write timeout it had before).
const SEND_STALL: Duration = Duration::from_secs(10);

#[cfg(target_os = "linux")]
const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
#[cfg(all(unix, not(target_os = "linux")))]
const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT; // (Rust programs ignore SIGPIPE)

impl Tcp {
    pub fn new(stream: TcpStream) -> Tcp {
        Tcp { stream, inbuf: Vec::new() }
    }

    /// A whole frame's body from `inbuf`, when one is there.
    fn take_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.inbuf.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_be_bytes(self.inbuf[..4].try_into().unwrap()) as usize;
        if n > MAX_INBOUND {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
        }
        if self.inbuf.len() < 4 + n {
            return Ok(None);
        }
        let b = self.inbuf[4..4 + n].to_vec();
        self.inbuf.drain(..4 + n);
        Ok(Some(b))
    }

    /// Write all of `b`; while the socket has no room, what the peer sends is read into `inbuf` (unix).
    #[cfg(unix)]
    fn write_reading(&mut self, b: &[u8]) -> io::Result<()> {
        use std::os::unix::io::AsRawFd;
        let fd = self.stream.as_raw_fd();
        let mut off = 0usize;
        let mut moved = std::time::Instant::now();
        let mut chunk = [0u8; 16 * 1024];
        while off < b.len() {
            // SAFETY: send on our own socket's fd with a buffer slice we own; MSG_DONTWAIT makes this one call
            // non-blocking without changing the socket's mode (its reads keep their timeout).
            let w = unsafe { libc::send(fd, b[off..].as_ptr() as *const libc::c_void, b.len() - off, SEND_FLAGS) };
            if w > 0 {
                off += w as usize;
                moved = std::time::Instant::now();
                continue;
            }
            let e = io::Error::last_os_error();
            if w == 0 || !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) {
                return Err(if w == 0 { io::Error::new(io::ErrorKind::WriteZero, "wrote nothing") } else { e });
            }
            if moved.elapsed() >= SEND_STALL {
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!("send moved nothing for {} s", SEND_STALL.as_secs())));
            }
            let room = self.inbuf.len() < INBUF_MAX;
            let mut pfd = libc::pollfd { fd, events: libc::POLLOUT | if room { libc::POLLIN } else { 0 }, revents: 0 };
            // SAFETY: one pollfd we own, count 1.
            let r = unsafe { libc::poll(&mut pfd, 1, 200) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if room && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                // SAFETY: recv into our own stack buffer; MSG_DONTWAIT, so it never blocks.
                let n = unsafe { libc::recv(fd, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len(), libc::MSG_DONTWAIT) };
                if n > 0 {
                    self.inbuf.extend_from_slice(&chunk[..n as usize]);
                } else if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed while we were sending"));
                }
            }
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn write_reading(&mut self, b: &[u8]) -> io::Result<()> {
        self.stream.write_all(b)
    }
}

impl Transport for Tcp {
    fn send(&mut self, body: &[u8]) -> io::Result<()> {
        if body.len() > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
        }
        let mut b = Vec::with_capacity(4 + body.len());
        b.extend_from_slice(&(body.len() as u32).to_be_bytes());
        b.extend_from_slice(body);
        self.write_reading(&b)
    }
    /// The next frame. A read timeout keeps what was read so far (the next call goes on from there).
    fn recv(&mut self) -> io::Result<Vec<u8>> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            if let Some(b) = self.take_frame()? {
                return Ok(b);
            }
            let n = self.stream.read(&mut chunk)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer"));
            }
            self.inbuf.extend_from_slice(&chunk[..n]);
        }
    }
    fn set_read_timeout(&mut self, d: Duration) -> io::Result<()> {
        self.stream.set_read_timeout(Some(d))
    }
    fn wait_readable(&mut self, d: Duration) -> io::Result<bool> {
        // A whole frame already here is ready; a part of one waits for the rest like an empty buffer.
        if self.inbuf.len() >= 4 && self.inbuf.len() >= 4 + u32::from_be_bytes(self.inbuf[..4].try_into().unwrap()) as usize {
            return Ok(true);
        }
        peek_tcp(&self.stream, d)
    }
    fn describe(&self) -> String {
        self.stream.peer_addr().map(|a| a.to_string()).unwrap_or_default()
    }
}

// ---------------- WebSocket over TLS ----------------

type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

pub struct Wss {
    s: TlsStream,
    url: String,
    /// Bytes of a WebSocket message being assembled across continuation frames.
    partial: Vec<u8>,
    /// The link's byte stream carried in WebSocket messages, as on TCP
    /// (u32 BE length + body); frames may span or share messages.
    inbox: Vec<u8>,
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}


fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

impl Wss {
    /// Connect to `wss://host[:port]/path`.
    pub fn connect(url: &str, timeout: Duration) -> io::Result<Wss> {
        Self::connect_checked(url, timeout, &|_| true)
    }

    /// Connect as `connect` does, only if every address the host resolves to passes `ok`.
    pub fn connect_checked(url: &str, timeout: Duration, ok: &dyn Fn(&std::net::IpAddr) -> bool) -> io::Result<Wss> {
        let rest = url.strip_prefix("wss://").ok_or_else(|| bad("not a wss:// URL"))?;
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/mesh"),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse().unwrap()),
            _ => (hostport, 443u16),
        };
        let all: Vec<std::net::SocketAddr> = (host, port).to_socket_addrs()?.collect();
        if all.iter().any(|a| !ok(&a.ip())) {
            return Err(bad(&format!("{host} resolves to an address not to dial")));
        }
        let sa = all.first().copied().ok_or_else(|| bad("cannot resolve host"))?;
        let tcp = TcpStream::connect_timeout(&sa, timeout)?;
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;
        tcp.set_nodelay(true)?;
        let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_| bad("bad host name"))?;
        let conn = rustls::ClientConnection::new(tls_config(), name).map_err(|e| bad(&e.to_string()))?;
        let mut s = rustls::StreamOwned::new(conn, tcp);

        use base64::Engine as _;
        let key = base64::engine::general_purpose::STANDARD.encode(crate::random::bytes::<16>());
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: arcade/1.0\r\n\r\n"
        );
        s.write_all(req.as_bytes())?;
        // Read the HTTP response head byte by byte (it is short) so no frame bytes are lost.
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b)?;
            head.push(b[0]);
            if head.len() > 8192 {
                return Err(bad("oversized HTTP response"));
            }
        }
        let text = String::from_utf8_lossy(&head);
        if !text.starts_with("HTTP/1.1 101") {
            return Err(bad(&format!("WebSocket refused: {}", text.lines().next().unwrap_or(""))));
        }
        Ok(Wss { s, url: url.into(), partial: Vec::new(), inbox: Vec::new() })
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut f = Vec::with_capacity(14 + payload.len());
        f.push(0x80 | opcode); // FIN
        let n = payload.len();
        if n < 126 {
            f.push(0x80 | n as u8);
        } else if n <= 0xffff {
            f.push(0x80 | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            f.push(0x80 | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
        let mask: [u8; 4] = crate::random::bytes();
        f.extend_from_slice(&mask);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.s.write_all(&f)?;
        self.s.flush()
    }
}

impl Wss {
    /// Next whole WebSocket message.
    fn message(&mut self) -> io::Result<Vec<u8>> {
        loop {
            let mut h = [0u8; 2];
            self.s.read_exact(&mut h)?;
            let fin = h[0] & 0x80 != 0;
            let opcode = h[0] & 0x0f;
            let masked = h[1] & 0x80 != 0;
            let mut n = (h[1] & 0x7f) as usize;
            if n == 126 {
                let mut e = [0u8; 2];
                self.s.read_exact(&mut e)?;
                n = u16::from_be_bytes(e) as usize;
            } else if n == 127 {
                let mut e = [0u8; 8];
                self.s.read_exact(&mut e)?;
                n = u64::from_be_bytes(e) as usize;
            }
            if n > MAX_WS_MESSAGE {
                return Err(bad("message too large"));
            }
            let mut mask = [0u8; 4];
            if masked {
                self.s.read_exact(&mut mask)?;
            }
            let mut p = vec![0u8; n];
            self.s.read_exact(&mut p)?;
            if masked {
                for (i, b) in p.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            match opcode {
                0x9 => self.write_frame(0xA, &p)?, // ping -> pong
                0xA => {}
                0x8 => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "WebSocket closed")),
                0x0 | 0x1 | 0x2 => {
                    self.partial.extend_from_slice(&p);
                    if self.partial.len() > MAX_WS_MESSAGE {
                        return Err(bad("message too large"));
                    }
                    if fin {
                        return Ok(std::mem::take(&mut self.partial));
                    }
                }
                _ => return Err(bad("unknown WebSocket opcode")),
            }
        }
    }

}

impl Transport for Wss {
    fn send(&mut self, body: &[u8]) -> io::Result<()> {
        if body.len() > MAX_FRAME {
            return Err(bad("frame too large"));
        }
        let mut b = Vec::with_capacity(4 + body.len());
        b.extend_from_slice(&(body.len() as u32).to_be_bytes());
        b.extend_from_slice(body);
        self.write_frame(0x2, &b)
    }

    fn recv(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if self.inbox.len() >= 4 {
                let n = u32::from_be_bytes(self.inbox[..4].try_into().unwrap()) as usize;
                if n > MAX_INBOUND {
                    return Err(bad("frame too large"));
                }
                if self.inbox.len() >= 4 + n {
                    let body = self.inbox[4..4 + n].to_vec();
                    self.inbox.drain(..4 + n);
                    return Ok(body);
                }
            }
            let m = self.message()?;
            self.inbox.extend_from_slice(&m);
        }
    }

    fn set_read_timeout(&mut self, d: Duration) -> io::Result<()> {
        self.s.sock.set_read_timeout(Some(d))
    }
    fn wait_readable(&mut self, d: Duration) -> io::Result<bool> {
        if !self.inbox.is_empty() || !self.partial.is_empty() {
            return Ok(true);
        }
        if let Ok(st) = self.s.conn.process_new_packets() {
            if st.plaintext_bytes_to_read() > 0 {
                return Ok(true);
            }
        }
        peek_tcp(&self.s.sock, d)
    }

    fn describe(&self) -> String {
        self.url.clone()
    }
}

// ---------------- WebSocket, accepted (wss://host/mesh with TLS ended by a proxy in front) ----------------

/// The answer to a WebSocket upgrade's Sec-WebSocket-Key (RFC 6455 §4.2.2).
pub fn ws_accept_key(key: &str) -> String {
    use base64::Engine as _;
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(key.trim().as_bytes());
    h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(h.finalize())
}

/// The server side of [`Wss`]: an upgrade answered on a plain TCP connection (a proxy in front holds the TLS), then
/// the link's byte stream (u32 BE length + body, as on TCP) in binary messages. The client's frames must be masked;
/// ours aren't (RFC 6455 §5.1).
pub struct WsServer {
    s: TcpStream,
    /// Bytes read past the HTTP head before the upgrade was answered, read first.
    pre: Vec<u8>,
    desc: String,
    partial: Vec<u8>,
    inbox: Vec<u8>,
}

impl WsServer {
    /// Answer the upgrade (its Sec-WebSocket-Key `key`, the head already read); `pre`: bytes read past the head.
    pub fn accept(mut s: TcpStream, key: &str, pre: Vec<u8>, desc: String) -> io::Result<WsServer> {
        if key.trim().is_empty() || key.len() > 64 {
            return Err(bad("no Sec-WebSocket-Key"));
        }
        s.set_nodelay(true)?;
        s.set_write_timeout(Some(Duration::from_secs(10)))?;
        let head = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            ws_accept_key(key)
        );
        s.write_all(head.as_bytes())?;
        Ok(WsServer { s, pre, desc, partial: Vec::new(), inbox: Vec::new() })
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let n = buf.len().min(self.pre.len());
        buf[..n].copy_from_slice(&self.pre[..n]);
        self.pre.drain(..n);
        if n < buf.len() {
            self.s.read_exact(&mut buf[n..])?;
        }
        Ok(())
    }

    fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut f = Vec::with_capacity(10 + payload.len());
        f.push(0x80 | opcode); // FIN, not masked
        let n = payload.len();
        if n < 126 {
            f.push(n as u8);
        } else if n <= 0xffff {
            f.push(126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            f.push(127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
        f.extend_from_slice(payload);
        self.s.write_all(&f)?;
        self.s.flush()
    }

    /// Next whole WebSocket message (pings answered, a close ends it).
    fn message(&mut self) -> io::Result<Vec<u8>> {
        loop {
            let mut h = [0u8; 2];
            self.read_exact(&mut h)?;
            let fin = h[0] & 0x80 != 0;
            let opcode = h[0] & 0x0f;
            if h[1] & 0x80 == 0 {
                return Err(bad("unmasked frame from a client"));
            }
            let mut n = (h[1] & 0x7f) as usize;
            if n == 126 {
                let mut e = [0u8; 2];
                self.read_exact(&mut e)?;
                n = u16::from_be_bytes(e) as usize;
            } else if n == 127 {
                let mut e = [0u8; 8];
                self.read_exact(&mut e)?;
                n = usize::try_from(u64::from_be_bytes(e)).unwrap_or(usize::MAX);
            }
            if n > MAX_WS_MESSAGE {
                return Err(bad("message too large"));
            }
            let mut mask = [0u8; 4];
            self.read_exact(&mut mask)?;
            let mut p = vec![0u8; n];
            self.read_exact(&mut p)?;
            for (i, b) in p.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
            match opcode {
                0x9 => self.write_frame(0xA, &p)?,
                0xA => {}
                0x8 => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "WebSocket closed")),
                0x0 | 0x1 | 0x2 => {
                    self.partial.extend_from_slice(&p);
                    if self.partial.len() > MAX_WS_MESSAGE {
                        return Err(bad("message too large"));
                    }
                    if fin {
                        return Ok(std::mem::take(&mut self.partial));
                    }
                }
                _ => return Err(bad("unknown WebSocket opcode")),
            }
        }
    }
}

impl Transport for WsServer {
    fn send(&mut self, body: &[u8]) -> io::Result<()> {
        if body.len() > MAX_FRAME {
            return Err(bad("frame too large"));
        }
        let mut b = Vec::with_capacity(4 + body.len());
        b.extend_from_slice(&(body.len() as u32).to_be_bytes());
        b.extend_from_slice(body);
        self.write_frame(0x2, &b)
    }

    fn recv(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if self.inbox.len() >= 4 {
                let n = u32::from_be_bytes(self.inbox[..4].try_into().unwrap()) as usize;
                if n > MAX_INBOUND {
                    return Err(bad("frame too large"));
                }
                if self.inbox.len() >= 4 + n {
                    let body = self.inbox[4..4 + n].to_vec();
                    self.inbox.drain(..4 + n);
                    return Ok(body);
                }
            }
            let m = self.message()?;
            self.inbox.extend_from_slice(&m);
            if self.inbox.len() > MAX_INBOUND + 4 {
                return Err(bad("frame too large"));
            }
        }
    }

    fn set_read_timeout(&mut self, d: Duration) -> io::Result<()> {
        self.s.set_read_timeout(Some(d))
    }

    fn wait_readable(&mut self, d: Duration) -> io::Result<bool> {
        if !self.inbox.is_empty() || !self.partial.is_empty() || !self.pre.is_empty() {
            return Ok(true);
        }
        peek_tcp(&self.s, d)
    }

    fn describe(&self) -> String {
        self.desc.clone()
    }
}

// ---------------- plain HTTPS GET (for public old-arcade routes) ----------------

/// GET `https://host/path` and return (status, body). HTTP/1.0 so the body is never chunked.
/// Bodies are capped at `max` bytes.
pub fn https_get(url: &str, timeout: Duration, max: usize) -> io::Result<(u16, Vec<u8>)> {
    let rest = url.strip_prefix("https://").ok_or_else(|| bad("not an https:// URL"))?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let sa = (host, 443u16).to_socket_addrs()?.next().ok_or_else(|| bad("cannot resolve host"))?;
    let tcp = TcpStream::connect_timeout(&sa, timeout)?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_| bad("bad host name"))?;
    let conn = rustls::ClientConnection::new(tls_config(), name).map_err(|e| bad(&e.to_string()))?;
    let mut s = rustls::StreamOwned::new(conn, tcp);
    let req = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: arcade/1.0\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes())?;
    let mut all = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                all.extend_from_slice(&buf[..n]);
                if all.len() > max + 16384 {
                    return Err(bad("response too large"));
                }
            }
            // Servers often close TLS without a close_notify; what we have is the answer.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
    }
    let split = all.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| bad("no HTTP head"))?;
    let head = String::from_utf8_lossy(&all[..split]);
    let status: u16 = head.split_whitespace().nth(1).and_then(|x| x.parse().ok()).ok_or_else(|| bad("bad status line"))?;
    Ok((status, all[split + 4..].to_vec()))
}

#[cfg(test)]
mod ws_server_tests {
    use super::*;

    /// RFC 6455 §1.3's example key and answer.
    #[test]
    fn the_accept_key_is_the_rfcs() {
        assert_eq!(ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    /// A client's masked binary messages carrying the link stream come out as its frames; ours go back unmasked; an
    /// unmasked client frame is refused.
    #[test]
    fn frames_both_ways() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                c.read_exact(&mut b).unwrap();
                head.push(b[0]);
            }
            assert!(String::from_utf8_lossy(&head).contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
            // Two link frames in one masked message: "hi", "there".
            let mut stream = Vec::new();
            for body in [&b"hi"[..], b"there"] {
                stream.extend_from_slice(&(body.len() as u32).to_be_bytes());
                stream.extend_from_slice(body);
            }
            let mask = [1u8, 2, 3, 4];
            let mut f = vec![0x82, 0x80 | stream.len() as u8];
            f.extend_from_slice(&mask);
            f.extend(stream.iter().enumerate().map(|(i, x)| x ^ mask[i % 4]));
            c.write_all(&f).unwrap();
            // Our answer: one unmasked binary message, length + "ok".
            let mut h = [0u8; 2];
            c.read_exact(&mut h).unwrap();
            assert_eq!((h[0], h[1]), (0x82, 6));
            let mut p = [0u8; 6];
            c.read_exact(&mut p).unwrap();
            assert_eq!(&p, b"\0\0\0\x02ok");
            // An unmasked frame is refused.
            c.write_all(&[0x82, 0x01, 0x00]).unwrap();
        });
        let (s, _) = l.accept().unwrap();
        let mut w = WsServer::accept(s, "dGhlIHNhbXBsZSBub25jZQ==", Vec::new(), "test".into()).unwrap();
        w.set_read_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(w.recv().unwrap(), b"hi");
        assert_eq!(w.recv().unwrap(), b"there");
        w.send(b"ok").unwrap();
        assert!(w.recv().is_err(), "unmasked client frame");
        client.join().unwrap();
    }
}

#[cfg(test)]
mod tcp_tests {
    use super::*;

    fn pair() -> (Tcp, Tcp) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (b, _) = l.accept().unwrap();
        for s in [&a, &b] {
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            small_buffers(s);
        }
        (Tcp::new(a), Tcp::new(b))
    }

    /// Small socket buffers, so a few hundred kB fill both ways as a busy link's megabytes do.
    #[cfg(unix)]
    fn small_buffers(s: &TcpStream) {
        use std::os::unix::io::AsRawFd;
        let v: libc::c_int = 32 * 1024;
        for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
            // SAFETY: setsockopt on our own socket with an int we own.
            unsafe { libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, opt, &v as *const _ as *const libc::c_void, std::mem::size_of::<libc::c_int>() as libc::socklen_t) };
        }
    }
    #[cfg(not(unix))]
    fn small_buffers(_: &TcpStream) {}

    /// Both ends send a large backlog before reading anything: with blocking writes both stuck until the write
    /// timeout; now each takes the other's frames in while it waits, and both get everything, in order.
    #[cfg(unix)]
    #[test]
    fn both_ends_sending_at_once_do_not_block_each_other() {
        let (a, b) = pair();
        const N: usize = 120; // 120 x 60 kB ≈ 7 MB each way, far over the buffers
        let run = |mut t: Tcp, tag: u8| {
            std::thread::spawn(move || {
                for i in 0..N {
                    let mut body = vec![tag; 60 * 1024];
                    body[..4].copy_from_slice(&(i as u32).to_be_bytes());
                    t.send(&body).unwrap();
                }
                for i in 0..N {
                    let f = t.recv().unwrap();
                    assert_eq!(f.len(), 60 * 1024);
                    assert_eq!(u32::from_be_bytes(f[..4].try_into().unwrap()) as usize, i);
                    assert_eq!(f[100], if tag == 1 { 2 } else { 1 });
                }
            })
        };
        let t0 = std::time::Instant::now();
        let (ha, hb) = (run(a, 1), run(b, 2));
        ha.join().unwrap();
        hb.join().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(8), "took {:?}", t0.elapsed());
    }

    /// A frame whose rest comes after the read timeout: the part read stays, and the next recv returns the whole frame
    /// (it used to be lost, and the next frame was read from its middle).
    #[test]
    fn a_frame_cut_by_the_read_timeout_is_kept() {
        let (mut a, mut b) = pair();
        b.set_read_timeout(Duration::from_millis(100)).unwrap();
        let body = vec![7u8; 1000];
        let mut wire = (body.len() as u32).to_be_bytes().to_vec();
        wire.extend_from_slice(&body);
        a.stream.write_all(&wire[..500]).unwrap();
        let e = b.recv().unwrap_err();
        assert!(matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut), "{e}");
        assert!(!b.wait_readable(Duration::from_millis(10)).unwrap(), "half a frame isn't ready");
        a.stream.write_all(&wire[500..]).unwrap();
        a.send(b"next").unwrap();
        assert_eq!(b.recv().unwrap(), body);
        assert_eq!(b.recv().unwrap(), b"next");
    }
}
