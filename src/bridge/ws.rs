//! A minimal RFC 6455 server: loopback only, text frames. Who the client is gets settled
//! by the bridge above it, with a challenge that never sends the key.
//! Text messages are all the Figma plugin sends, so there are no extensions or
//! subprotocols, and kit needs no WebSocket dependency.

use std::borrow::Cow;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

/// RFC 6455 handshake suffix.
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Largest message accepted from a plugin (a big node tree as JSON).
const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// Largest HTTP request head, as Node's default: a handshake is a few hundred bytes.
const MAX_HEAD: usize = 16 * 1024;
/// A client has this long to send its handshake; one that stalls is dropped.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

const FORBIDDEN: &[u8] = b"HTTP/1.1 403 Forbidden\r\n\r\n";
const BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
const HEAD_TOO_LARGE: &[u8] =
    b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n";
const WEBSOCKET_ONLY: &[u8] = b"HTTP/1.1 426 Upgrade Required\r\nContent-Type: text/plain\r\nContent-Length: 27\r\nConnection: close\r\n\r\nkit bridge: WebSocket only\n";

/// What the server does with its connections.
pub trait Handler: Send + Sync + 'static {
    /// Per-connection state, handed back with each message and on close.
    type Conn: Send + Sync;
    /// A client passed the handshake on `port`; it is not known to be the plugin yet.
    fn open(&self, socket: Socket, port: u16) -> Self::Conn;
    fn message(&self, conn: &Self::Conn, text: String);
    /// The connection closed, from either side: called once, right away.
    fn close(&self, conn: Self::Conn);
    /// A loopback client with origin "null" or none that sent a key in the address: an outdated plugin, or a page posing as one.
    fn refused(&self);
}

/// Sending side of one connection; clones share it.
#[derive(Clone)]
pub struct Socket(Arc<SocketState>);

struct SocketState {
    outgoing: mpsc::UnboundedSender<Out>,
    closed: watch::Sender<bool>,
}

/// What a socket queues for its writer.
pub(crate) enum Out {
    Frame(Vec<u8>),
    Close,
}

impl Socket {
    /// A socket and the frames it queues, for `write_frames`.
    pub(crate) fn new() -> (Socket, mpsc::UnboundedReceiver<Out>) {
        let (outgoing, frames) = mpsc::unbounded_channel();
        let (closed, _) = watch::channel(false);
        (Socket(Arc::new(SocketState { outgoing, closed })), frames)
    }

    pub fn send(&self, text: &str) {
        self.frame(0x1, text.as_bytes());
    }

    /// Sends a close frame and ends the connection; reading stops at once.
    pub fn close(&self) {
        if !self.0.closed.send_replace(true) {
            let _ = self.0.outgoing.send(Out::Close);
        }
    }

    fn frame(&self, opcode: u8, payload: &[u8]) {
        if !self.is_closed() {
            let _ = self.0.outgoing.send(Out::Frame(frame(opcode, payload)));
        }
    }

    fn is_closed(&self) -> bool {
        *self.0.closed.borrow()
    }

    async fn closed(&self) {
        let _ = self.0.closed.subscribe().wait_for(|closed| *closed).await;
    }
}

/// A server frame: unmasked, final, with the shortest length encoding.
fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => out.push(n as u8),
        n if n < 65536 => {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

/// Writes queued frames until the socket closes, then ends the stream.
async fn write_frames<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut frames: mpsc::UnboundedReceiver<Out>,
    socket: &Socket,
) {
    while let Some(out) = frames.recv().await {
        let done = match out {
            Out::Frame(bytes) => writer.write_all(&bytes).await.is_err(),
            Out::Close => {
                let _ = writer.write_all(&frame(0x8, &[])).await;
                true
            }
        };
        if done {
            break;
        }
    }
    let _ = writer.shutdown().await;
    // A failed write ends the reading too.
    socket.0.closed.send_replace(true);
}

/// The fixed part of a frame header.
struct Header {
    opcode: u8,
    fin: bool,
    len: u64,
    /// Where the mask key starts, when the frame is masked.
    mask_at: Option<usize>,
    /// Where the payload starts.
    start: usize,
}

fn parse_header(buf: &[u8]) -> Option<Header> {
    let (&b0, &b1) = (buf.first()?, buf.get(1)?);
    let (len, offset) = match b1 & 0x7f {
        126 => (
            u16::from_be_bytes(buf.get(2..4)?.try_into().ok()?) as u64,
            4,
        ),
        127 => (u64::from_be_bytes(buf.get(2..10)?.try_into().ok()?), 10),
        n => (n as u64, 2),
    };
    let masked = b1 & 0x80 != 0;
    Some(Header {
        opcode: b0 & 0x0f,
        fin: b0 & 0x80 != 0,
        len,
        mask_at: masked.then_some(offset),
        start: if masked { offset + 4 } else { offset },
    })
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Reads frames until the connection closes (close frame, end of stream, a
/// message over `max` bytes, or `socket.close()`), passing each text message on.
/// `buf` holds bytes already read past the handshake.
async fn read_frames<R: AsyncRead + Unpin>(
    mut reader: R,
    mut buf: Vec<u8>,
    socket: &Socket,
    max: usize,
    mut on_message: impl FnMut(String),
) {
    let mut message = Vec::new();
    let mut in_message = false;
    loop {
        while let Some(header) = parse_header(&buf) {
            if socket.is_closed() {
                return;
            }
            if header.len > max as u64 {
                return socket.close();
            }
            let end = header.start + header.len as usize;
            if buf.len() < end {
                buf.reserve(end - buf.len());
                break;
            }
            let rest = buf.split_off(end);
            let mut payload = std::mem::replace(&mut buf, rest);
            if let Some(at) = header.mask_at {
                let mask = [
                    payload[at],
                    payload[at + 1],
                    payload[at + 2],
                    payload[at + 3],
                ];
                for chunk in payload[header.start..].chunks_mut(4) {
                    chunk.iter_mut().zip(mask).for_each(|(b, m)| *b ^= m);
                }
            }
            payload.drain(..header.start);
            match header.opcode {
                0x8 => return socket.close(),
                0x9 => socket.frame(0xa, &payload),
                0x1 | 0x0 if header.opcode == 0x1 || in_message => {
                    // Each frame is checked above; this bounds a message sent as endless fragments.
                    if message.len() + payload.len() > max {
                        return socket.close();
                    }
                    if message.is_empty() {
                        message = payload;
                    } else {
                        message.extend_from_slice(&payload);
                    }
                    in_message = !header.fin;
                    if header.fin {
                        on_message(text(std::mem::take(&mut message)));
                    }
                }
                // Binary frames and pongs are ignored.
                _ => {}
            }
        }
        if socket.is_closed() {
            return;
        }
        if buf.capacity() - buf.len() < 4096 {
            buf.reserve(16 * 1024);
        }
        let read = tokio::select! {
            read = reader.read_buf(&mut buf) => read,
            () = socket.closed() => return,
        };
        // The client went away without a close frame: end our side too.
        if !matches!(read, Ok(n) if n > 0) {
            return socket.close();
        }
    }
}

/// Reads an HTTP head: the head through its blank line and the bytes after it,
/// `None` when it grows past `MAX_HEAD`, an error when the stream ends first.
pub(crate) async fn read_head<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::with_capacity(1024);
    let mut searched = 0;
    loop {
        if let Some(at) = buf[searched..].windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(searched + at + 4);
            return Ok(Some((buf, rest)));
        }
        if buf.len() > MAX_HEAD {
            return Ok(None);
        }
        searched = buf.len().saturating_sub(3);
        buf.reserve(2048);
        if reader.read_buf(&mut buf).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}

/// An HTTP request head.
struct Request<'a> {
    target: &'a str,
    headers: Vec<(&'a str, &'a str)>,
}

impl<'a> Request<'a> {
    fn parse(head: &'a [u8]) -> Option<Request<'a>> {
        let head = std::str::from_utf8(head).ok()?;
        let mut lines = head.split("\r\n");
        let mut start = lines.next()?.split(' ');
        let (_method, target, version) = (start.next()?, start.next()?, start.next()?);
        if !version.starts_with("HTTP/") || start.next().is_some() {
            return None;
        }
        let mut headers = Vec::new();
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':')?;
            headers.push((name, value.trim_matches([' ', '\t'])));
        }
        Some(Request { target, headers })
    }

    /// A header as Node reports it: the first `Host`, other repeated headers joined with ", ".
    fn header(&self, name: &str) -> Option<Cow<'a, str>> {
        let mut values = self
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|&(_, v)| v);
        let first = values.next()?;
        if name.eq_ignore_ascii_case("host") {
            return Some(Cow::Borrowed(first));
        }
        Some(match values.next() {
            None => Cow::Borrowed(first),
            Some(second) => {
                Cow::Owned(values.fold(format!("{first}, {second}"), |all, v| all + ", " + v))
            }
        })
    }

    /// Node hands a request to `upgrade` when it asks for one: `Connection: upgrade` and an `Upgrade` header.
    fn wants_upgrade(&self) -> bool {
        let connection = self.header("connection").unwrap_or_default();
        self.header("upgrade").is_some()
            && connection
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    }
}

/// Why a handshake gets no WebSocket.
#[derive(Debug, PartialEq)]
enum Refusal {
    BadRequest,
    NotUpgrade,
    Forbidden,
    /// Counted: a plugin that still sends its key in the address (it must not travel), or a page posing as one.
    KeyInAddress,
}

/// Checks a handshake: its `Sec-WebSocket-Accept` value, or why it is refused.
/// Websites are refused by origin. A sandboxed iframe also sends origin "null": the
/// bridge tells it from the plugin by a challenge only the key's holder can answer.
fn check(head: &[u8], port: u16) -> Result<String, Refusal> {
    let request = Request::parse(head).ok_or(Refusal::BadRequest)?;
    if !request.wants_upgrade() {
        return Err(Refusal::NotUpgrade);
    }
    let origin_ok = request
        .header("origin")
        .is_none_or(|origin| origin == "null");
    // Host headers a loopback client sends; anything else is DNS rebinding or not meant for kit.
    let host = request.header("host").unwrap_or_default();
    let host_ok = host
        .strip_suffix(port.to_string().as_str())
        .and_then(|name| name.strip_suffix(':'))
        .is_some_and(|name| matches!(name, "localhost" | "127.0.0.1" | "[::1]"));
    let Some(nonce) = request
        .header("sec-websocket-key")
        .filter(|_| origin_ok && host_ok)
    else {
        return Err(Refusal::Forbidden);
    };
    let base = Url::parse("ws://localhost").expect("a valid base URL");
    let url = Url::options()
        .base_url(Some(&base))
        .parse(request.target)
        .ok();
    if url
        .as_ref()
        .is_some_and(|url| url.query_pairs().any(|(name, _)| name == "key"))
    {
        return Err(Refusal::KeyInAddress);
    }
    let hash = aws_lc_rs::digest::digest(
        &aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{nonce}{GUID}").as_bytes(),
    );
    Ok(STANDARD.encode(hash.as_ref()))
}

/// One TCP connection: the handshake, then the WebSocket until either side closes it or the server stops.
async fn serve<H: Handler>(
    stream: TcpStream,
    port: u16,
    handler: Arc<H>,
    mut stop: watch::Receiver<bool>,
) {
    let (mut reader, mut writer) = stream.into_split();
    let head = tokio::select! {
        head = tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut reader)) => match head {
            Ok(head) => head,
            Err(_) => return,
        },
        _ = stop.wait_for(|stop| *stop) => return,
    };
    let outcome = match head {
        Ok(Some((head, rest))) => match check(&head, port) {
            Ok(accept) => Ok((accept, rest)),
            Err(refusal) => Err(match refusal {
                Refusal::BadRequest => BAD_REQUEST,
                Refusal::NotUpgrade => WEBSOCKET_ONLY,
                Refusal::Forbidden => FORBIDDEN,
                Refusal::KeyInAddress => {
                    handler.refused();
                    FORBIDDEN
                }
            }),
        },
        Ok(None) => Err(HEAD_TOO_LARGE),
        Err(_) => return,
    };
    let (accept, rest) = match outcome {
        Ok(upgrade) => upgrade,
        Err(response) => {
            let _ = writer.write_all(response).await;
            let _ = writer.shutdown().await;
            return;
        }
    };
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if writer.write_all(response.as_bytes()).await.is_err() {
        return;
    }
    let (socket, frames) = Socket::new();
    let conn = handler.open(socket.clone(), port);
    let reading = async {
        read_frames(reader, rest, &socket, MAX_MESSAGE, |text| {
            handler.message(&conn, text)
        })
        .await;
        handler.close(conn);
    };
    let stopping = async {
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => socket.close(),
            () = socket.closed() => {}
        }
    };
    tokio::join!(reading, write_frames(writer, frames, &socket), stopping);
}

async fn accept_loop<H: Handler>(
    listener: TcpListener,
    port: u16,
    handler: Arc<H>,
    mut stop: watch::Receiver<bool>,
) {
    let stopping = stop.clone();
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    connections.spawn(serve(stream, port, handler.clone(), stopping.clone()));
                }
            }
            // Finished connections, so the set does not grow.
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            _ = stop.wait_for(|stop| *stop) => break,
        }
    }
    drop(listener);
    // Connections end on the stop signal; a stuck one does not hold up `close` (dropping the set aborts it).
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while connections.join_next().await.is_some() {}
    })
    .await;
}

/// A listening server; `close` stops it.
pub struct Server {
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl Server {
    /// Closes every connection, stops listening and releases the port.
    pub async fn close(self) {
        self.stop.send_replace(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}

/// Listens on loopback only: 127.0.0.1, whose bind takes the port or fails,
/// plus ::1 when available. Accepts upgrades that name a loopback host, come
/// without an origin or with origin "null" (what a Figma plugin iframe sends),
/// or with origin "null" (what a Figma plugin iframe sends).
pub async fn listen<H: Handler>(port: u16, handler: Arc<H>) -> io::Result<Server> {
    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    // Browsers may resolve localhost to ::1 first; best effort, IPv4 is enough.
    let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await.ok();
    let (stop, stopped) = watch::channel(false);
    let tasks = std::iter::once(v4)
        .chain(v6)
        .map(|listener| {
            tokio::spawn(accept_loop(
                listener,
                port,
                handler.clone(),
                stopped.clone(),
            ))
        })
        .collect();
    Ok(Server { stop, tasks })
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;

    use super::*;

    /// A socket on an in-memory stream whose other end plays the client; the task yields the messages once it closes.
    fn socket(max: usize) -> (DuplexStream, JoinHandle<Vec<String>>) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let task = tokio::spawn(async move {
            let (reader, writer) = tokio::io::split(server);
            let (socket, frames) = Socket::new();
            let mut messages = Vec::new();
            tokio::join!(
                read_frames(reader, Vec::new(), &socket, max, |text| messages.push(text)),
                write_frames(writer, frames, &socket)
            );
            messages
        });
        (client, task)
    }

    /// An unmasked client frame, as Node's test pushed them.
    fn client_frame(opcode: u8, fin: bool, payload: &str) -> Vec<u8> {
        let mut out = vec![if fin { 0x80 } else { 0 } | opcode, payload.len() as u8];
        out.extend_from_slice(payload.as_bytes());
        out
    }

    async fn closed(task: JoinHandle<Vec<String>>) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the socket closes")
            .unwrap()
    }

    #[tokio::test]
    async fn joins_fragments_into_one_message() {
        let (mut client, task) = socket(100);
        let frames = [
            client_frame(0x1, false, "hel"),
            client_frame(0x0, false, "lo "),
            client_frame(0x0, true, "kit"),
            client_frame(0x8, true, ""),
        ]
        .concat();
        client.write_all(&frames).await.unwrap();
        assert_eq!(closed(task).await, ["hello kit"]);
    }

    #[tokio::test]
    async fn closes_the_connection_when_fragments_add_up_to_more_than_the_largest_message() {
        let (mut client, task) = socket(100);
        for frame in [
            client_frame(0x1, false, &"x".repeat(60)),
            client_frame(0x0, false, &"x".repeat(60)),
            client_frame(0x0, true, "x"),
        ] {
            let _ = client.write_all(&frame).await;
        }
        assert!(closed(task).await.is_empty());
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, [0x88, 0]);
    }

    #[tokio::test]
    async fn closes_the_connection_on_one_frame_over_the_largest_message() {
        let (mut client, task) = socket(100);
        // Only the header: kit refuses before the payload arrives.
        client
            .write_all(&[0x81, 127, 0, 0, 0, 0, 0, 0, 0, 101])
            .await
            .unwrap();
        assert!(closed(task).await.is_empty());
    }

    #[tokio::test]
    async fn answers_ping_with_pong_unmasks_frames_and_ignores_binary_and_pong() {
        let (mut client, task) = socket(100);
        let mask = [1, 2, 3, 4];
        let masked: Vec<u8> = b"hi kit"
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i % 4])
            .collect();
        let frames = [
            vec![0x89, 0x80 | 2],
            mask.to_vec(),
            "ab".bytes()
                .enumerate()
                .map(|(i, b)| b ^ mask[i % 4])
                .collect(),
            vec![0x81, 0x80 | 6],
            mask.to_vec(),
            masked,
            client_frame(0x2, true, "binary"),
            client_frame(0xa, true, "pong"),
        ]
        .concat();
        client.write_all(&frames).await.unwrap();
        let mut pong = [0; 4];
        client.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"\x8a\x02ab");
        drop(client);
        assert_eq!(closed(task).await, ["hi kit"]);
    }

    #[test]
    fn server_frames_use_the_shortest_length() {
        assert_eq!(frame(0x1, &[7; 10])[..2], [0x81, 10]);
        assert_eq!(frame(0x1, &[7; 300])[..4], [0x81, 126, 1, 44]);
        let big = frame(0x1, &[7; 70_000]);
        assert_eq!(big[..10], [0x81, 127, 0, 0, 0, 0, 0, 1, 0x11, 0x70]);
        assert_eq!(big.len(), 70_010);
    }

    #[test]
    fn accepts_the_rfc_example_handshake() {
        let head = b"GET /chat?key=k HTTP/1.1\r\nHost: localhost:47000\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        let plain = b"GET /chat HTTP/1.1\r\nHost: localhost:47000\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        assert_eq!(
            check(plain, 47000),
            Ok("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=".to_string())
        );
        assert_eq!(check(head, 47000), Err(Refusal::KeyInAddress));
        assert_eq!(
            check(b"GET / HTTP/1.1\r\nHost: localhost:47000\r\n\r\n", 47000),
            Err(Refusal::NotUpgrade)
        );
        assert_eq!(check(b"nonsense\r\n\r\n", 47000), Err(Refusal::BadRequest));
    }
}
