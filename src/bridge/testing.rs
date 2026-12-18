//! (test) A fake kit bridge plugin over a real WebSocket, and raw handshakes.

use std::fmt::Write as _;
use std::io;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::ws::read_head;

/// A WebSocket client playing the plugin.
pub struct PluginClient {
    stream: TcpStream,
    /// Bytes read but not yet taken as frames.
    buf: Vec<u8>,
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).expect("random bytes");
    bytes
}

/// The status code of an HTTP response head.
fn status(head: &[u8]) -> Option<u16> {
    let line = head.split(|&b| b == b'\r').next()?;
    std::str::from_utf8(line)
        .ok()?
        .split(' ')
        .nth(1)?
        .parse()
        .ok()
}

impl PluginClient {
    /// Connects as the plugin does: the handshake, then the challenge answered with the
    /// key (which never travels) and kit's own proof checked.
    pub async fn connect(port: u16, key: &str) -> io::Result<PluginClient> {
        let mut client = PluginClient::connect_unverified(port).await?;
        let challenge = client
            .next_message()
            .await
            .ok_or_else(|| io::Error::other("no challenge"))?;
        let challenge: serde_json::Value = serde_json::from_str(&challenge)?;
        let theirs = challenge["nonce"].as_str().unwrap_or_default();
        let ours: String = random::<16>().iter().map(|b| format!("{b:02x}")).collect();
        let port_text = port.to_string();
        let answer = serde_json::json!({
            "type": "auth",
            "nonce": ours,
            "proof": super::proof(key, &["plugin", &port_text, theirs, &ours]),
        });
        client.send(&answer.to_string()).await;
        let ready = client
            .next_message()
            .await
            .ok_or_else(|| io::Error::other("refused the proof"))?;
        let ready: serde_json::Value = serde_json::from_str(&ready)?;
        if ready["proof"] != super::proof(key, &["server", &port_text, &ours, theirs]) {
            return Err(io::Error::other("kit's proof does not match"));
        }
        Ok(client)
    }

    /// Connects to `ws://localhost:{port}/` and stops there: no answer to the challenge.
    pub async fn connect_unverified(port: u16) -> io::Result<PluginClient> {
        PluginClient::connect_at(port, "/").await
    }

    /// Connects to `ws://localhost:{port}{path}`.
    pub async fn connect_at(port: u16, path: &str) -> io::Result<PluginClient> {
        let mut stream = TcpStream::connect(("localhost", port)).await?;
        let nonce = STANDARD.encode(random::<16>());
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {nonce}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let (head, buf) = read_head(&mut stream)
            .await?
            .ok_or_else(|| io::Error::other("response head too large"))?;
        let text = String::from_utf8_lossy(&head);
        if status(&head) != Some(101) {
            return Err(io::Error::other(format!("handshake refused: {text}")));
        }
        let hash = aws_lc_rs::digest::digest(
            &aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY,
            format!("{nonce}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
        );
        let accept = format!(
            "Sec-WebSocket-Accept: {}\r\n",
            STANDARD.encode(hash.as_ref())
        );
        if !text.contains(&accept) {
            return Err(io::Error::other(format!(
                "wrong Sec-WebSocket-Accept: {text}"
            )));
        }
        Ok(PluginClient { stream, buf })
    }

    /// The next text message from kit, `None` once the connection closed.
    pub async fn next_message(&mut self) -> Option<String> {
        loop {
            while let Some((opcode, payload)) = self.take_frame() {
                match opcode {
                    0x1 => return String::from_utf8(payload).ok(),
                    0x8 => return None,
                    0x9 => self.write_frame(0xa, &payload).await,
                    _ => {}
                }
            }
            self.buf.reserve(16 * 1024);
            match self.stream.read_buf(&mut self.buf).await {
                Ok(n) if n > 0 => {}
                _ => return None,
            }
        }
    }

    /// Sends a text message to kit.
    pub async fn send(&mut self, text: &str) {
        self.write_frame(0x1, text.as_bytes()).await;
    }

    /// A complete frame from kit (unmasked, never fragmented): its opcode and payload.
    fn take_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let buf = &self.buf;
        let (len, start) = match *buf.get(1)? & 0x7f {
            126 => (
                u16::from_be_bytes(buf.get(2..4)?.try_into().ok()?) as usize,
                4,
            ),
            127 => (
                u64::from_be_bytes(buf.get(2..10)?.try_into().ok()?) as usize,
                10,
            ),
            n => (n as usize, 2),
        };
        if buf.len() < start + len {
            return None;
        }
        let opcode = buf[0] & 0x0f;
        let payload = buf[start..start + len].to_vec();
        self.buf.drain(..start + len);
        Some((opcode, payload))
    }

    /// A masked client frame, as browsers send them.
    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mask = random::<4>();
        let mut out = Vec::with_capacity(payload.len() + 14);
        out.push(0x80 | opcode);
        match payload.len() {
            n if n < 126 => out.push(0x80 | n as u8),
            n if n < 65536 => {
                out.push(0x80 | 126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(0x80 | 127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        out.extend_from_slice(&mask);
        out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        let _ = self.stream.write_all(&out).await;
    }
}

/// The HTTP status of a WebSocket handshake to `127.0.0.1:{port}{path}`: `Host`
/// `localhost:{port}`, the upgrade headers and a valid `Sec-WebSocket-Key`, unless
/// `headers` replace or add some; an empty value leaves the header out. 101 when
/// kit upgraded; `None` without an answer.
pub async fn handshake(port: u16, headers: &[(&str, &str)], path: &str) -> Option<u16> {
    let host = format!("localhost:{port}");
    let mut fields = vec![
        ("Host", host.as_str()),
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("Sec-WebSocket-Version", "13"),
    ];
    for &(name, value) in headers {
        match fields
            .iter_mut()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            Some(field) => field.1 = value,
            None => fields.push((name, value)),
        }
    }
    let mut request = format!("GET {path} HTTP/1.1\r\n");
    for (name, value) in fields.iter().filter(|(_, value)| !value.is_empty()) {
        let _ = write!(request, "{name}: {value}\r\n");
    }
    request.push_str("\r\n");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    stream.write_all(request.as_bytes()).await.ok()?;
    let (head, _) = read_head(&mut stream).await.ok()??;
    status(&head)
}
