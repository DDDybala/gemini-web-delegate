use std::io;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 8 * 1024;
const MAX_TRAILER_BYTES: usize = 64 * 1024;
const OBSERVE_RETRY_TIMEOUT: Duration = Duration::from_millis(2500);
const OBSERVE_RETRY_BACKOFF: [Duration; 2] =
    [Duration::from_millis(150), Duration::from_millis(350)];

#[derive(Debug, Error)]
pub enum LocalHttpError {
    #[error("non-loopback host is forbidden: {0}")]
    NonLoopback(String),
    #[error("connection/io error: {0}")]
    Io(#[from] io::Error),
    #[error("request timed out after {0} ms")]
    Timeout(u64),
    #[error("malformed HTTP response: {0}")]
    Protocol(String),
    #[error("HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("resource_limit: {resource} exceeds {limit} bytes")]
    ResourceLimit {
        resource: &'static str,
        limit: usize,
    },
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct LocalHttpResponse {
    pub status: u16,
    pub body: String,
}

pub fn validate_loopback_host(host: &str) -> Result<(), LocalHttpError> {
    if matches!(host, "127.0.0.1" | "localhost") {
        Ok(())
    } else {
        Err(LocalHttpError::NonLoopback(host.to_owned()))
    }
}

fn check_limit(size: usize, limit: usize, resource: &'static str) -> Result<(), LocalHttpError> {
    if size > limit {
        Err(LocalHttpError::ResourceLimit { resource, limit })
    } else {
        Ok(())
    }
}
fn check_body_size(size: usize) -> Result<(), LocalHttpError> {
    check_limit(size, crate::budgets::HTTP_BODY_BYTES, "HTTP body")
}

pub fn request_raw(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<LocalHttpResponse, LocalHttpError>> + Send {
    let body_len = body.map_or(0, str::len);
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if let Some(b) = body {
        raw.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
            b.len()
        ));
    } else {
        raw.push_str("\r\n");
    }
    let (req_bytes, timeout_ms) = (raw.into_bytes(), timeout.as_millis() as u64);
    async move {
        check_body_size(body_len)?;
        let fut = async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
            let _ = stream.set_nodelay(true);
            stream.write_all(&req_bytes).await?;
            stream.flush().await?;
            Box::pin(read_http_response(&mut stream)).await
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| LocalHttpError::Timeout(timeout_ms))?
    }
}

async fn read_http_response(stream: &mut TcpStream) -> Result<LocalHttpResponse, LocalHttpError> {
    let (mut buf, mut tmp) = (Vec::new(), vec![0u8; 4096]);
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(
                io::Error::new(io::ErrorKind::UnexpectedEof, "EOF before HTTP headers").into(),
            );
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_HEADER_BYTES {
            return Err(LocalHttpError::Protocol(
                "HTTP headers exceed 64 KiB".into(),
            ));
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| LocalHttpError::Protocol("missing HTTP status code".into()))?;
    let (mut content_length, mut is_chunked) = (None::<usize>, false);
    for (name, val) in head.lines().skip(1).filter_map(|l| l.split_once(':')) {
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                let len = val
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| LocalHttpError::Protocol("invalid Content-Length".into()))?;
                if content_length.is_some_and(|p| p != len) {
                    return Err(LocalHttpError::Protocol(
                        "conflicting Content-Length".into(),
                    ));
                }
                content_length = Some(len);
            }
            "transfer-encoding" if val.to_ascii_lowercase().contains("chunked") => {
                is_chunked = true
            }
            _ => {}
        }
    }
    if is_chunked && content_length.is_some() {
        return Err(LocalHttpError::Protocol(
            "ambiguous HTTP body framing".into(),
        ));
    }
    let body_start = header_end + 4;
    if let Some(len) = content_length {
        check_body_size(len)?;
        let target = body_start.saturating_add(len);
        while buf.len() < target {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(
                    io::Error::new(io::ErrorKind::UnexpectedEof, "EOF before HTTP body").into(),
                );
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        return Ok(LocalHttpResponse {
            status,
            body: String::from_utf8_lossy(&buf[body_start..target]).into_owned(),
        });
    }
    if is_chunked {
        return Ok(LocalHttpResponse {
            status,
            body: decode_chunked(stream, &buf[body_start..]).await?,
        });
    }
    check_body_size(buf.len() - body_start)?;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        check_body_size(buf.len().saturating_add(n).saturating_sub(body_start))?;
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(LocalHttpResponse {
        status,
        body: String::from_utf8_lossy(&buf[body_start..]).into_owned(),
    })
}

fn parse_json<T: DeserializeOwned>(resp: LocalHttpResponse) -> Result<T, LocalHttpError> {
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub fn is_transient_error(err: &LocalHttpError, include_all_5xx: bool) -> bool {
    match err {
        LocalHttpError::Io(_) | LocalHttpError::Timeout(_) => true,
        LocalHttpError::HttpStatus { status, .. } => {
            if include_all_5xx {
                (500..=599).contains(status)
            } else {
                (502..=504).contains(status)
            }
        }
        _ => false,
    }
}

fn request_json<T: DeserializeOwned>(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<T, LocalHttpError>> + Send {
    let req = request_raw(port, method, path, body, timeout);
    async move { parse_json(req.await?) }
}
pub fn get_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<T, LocalHttpError>> + Send {
    request_json(port, "GET", path, None, timeout)
}
pub fn put_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<T, LocalHttpError>> + Send {
    request_json(port, "PUT", path, None, timeout)
}

pub async fn get_json_retry<T: DeserializeOwned>(
    port: u16,
    path: &str,
    initial_timeout: Duration,
) -> Result<T, LocalHttpError> {
    let mut res = get_json(port, path, initial_timeout).await;
    for delay in OBSERVE_RETRY_BACKOFF {
        if !res
            .as_ref()
            .err()
            .is_some_and(|e| is_transient_error(e, false))
        {
            break;
        }
        tokio::time::sleep(delay).await;
        res = get_json(port, path, OBSERVE_RETRY_TIMEOUT).await;
    }
    res
}

pub fn post_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    payload: &Value,
    timeout: Duration,
) -> impl std::future::Future<Output = Result<T, LocalHttpError>> + Send {
    let encoded = crate::budgets::encode_json(payload, crate::budgets::HTTP_BODY_BYTES)
        .map_err(|e| LocalHttpError::Protocol(e.to_string()))
        .and_then(|b| String::from_utf8(b).map_err(|e| LocalHttpError::Protocol(e.to_string())));
    let path = path.to_owned();
    async move { parse_json(request_raw(port, "POST", &path, Some(&encoded?), timeout).await?) }
}

struct ChunkReader<'a, R> {
    reader: &'a mut R,
    buf: Vec<u8>,
    pos: usize,
    wire_bytes: usize,
}
impl<'a, R: AsyncRead + Unpin> ChunkReader<'a, R> {
    fn new(reader: &'a mut R, initial: &[u8]) -> Result<Self, LocalHttpError> {
        check_limit(
            initial.len(),
            crate::budgets::HTTP_WIRE_BYTES,
            "HTTP chunk framing",
        )?;
        Ok(Self {
            reader,
            buf: initial.to_vec(),
            pos: 0,
            wire_bytes: initial.len(),
        })
    }
    async fn refill(&mut self) -> Result<(), LocalHttpError> {
        let mut tmp = [0u8; 4096];
        let n = self.reader.read(&mut tmp).await?;
        if n == 0 {
            return Err(
                io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked response").into(),
            );
        }
        self.wire_bytes = self
            .wire_bytes
            .checked_add(n)
            .ok_or_else(|| LocalHttpError::Protocol("chunk wire overflow".into()))?;
        check_limit(
            self.wire_bytes,
            crate::budgets::HTTP_WIRE_BYTES,
            "HTTP chunk framing",
        )?;
        self.buf.clear();
        self.buf.extend_from_slice(&tmp[..n]);
        self.pos = 0;
        Ok(())
    }
    async fn next_byte(&mut self) -> Result<u8, LocalHttpError> {
        if self.pos >= self.buf.len() {
            self.refill().await?;
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(b)
    }
    async fn read_crlf_line(
        &mut self,
        max_len: usize,
        resource: &'static str,
    ) -> Result<Vec<u8>, LocalHttpError> {
        let mut line = Vec::new();
        loop {
            match self.next_byte().await? {
                b'\r' => {
                    if self.next_byte().await? == b'\n' {
                        return Ok(line);
                    } else {
                        return Err(LocalHttpError::Protocol("invalid chunk CRLF".into()));
                    }
                }
                b'\n' => return Err(LocalHttpError::Protocol("bare LF in chunk framing".into())),
                b if (b < 0x20 && b != b'\t') || b == 0x7f => {
                    return Err(LocalHttpError::Protocol(
                        "control byte in chunk framing".into(),
                    ));
                }
                b => {
                    check_limit(line.len() + 1, max_len, resource)?;
                    line.push(b);
                }
            }
        }
    }
    async fn read_exact_into(
        &mut self,
        mut rem: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), LocalHttpError> {
        while rem > 0 {
            if self.pos >= self.buf.len() {
                self.refill().await?;
            }
            let take = rem.min(self.buf.len() - self.pos);
            check_body_size(out.len().saturating_add(take))?;
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            rem -= take;
        }
        Ok(())
    }
}

async fn decode_chunked<R: AsyncRead + Unpin>(
    stream: &mut R,
    initial: &[u8],
) -> Result<String, LocalHttpError> {
    let (mut reader, mut out) = (ChunkReader::new(stream, initial)?, Vec::new());
    loop {
        let line = reader
            .read_crlf_line(MAX_CHUNK_LINE_BYTES, "HTTP chunk line")
            .await?;
        let size_bytes = line.split(|&b| b == b';').next().unwrap_or(&[]);
        if size_bytes.is_empty() || !size_bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(LocalHttpError::Protocol("invalid chunk size".into()));
        }
        let len = usize::from_str_radix(
            std::str::from_utf8(size_bytes)
                .map_err(|_| LocalHttpError::Protocol("invalid chunk size".into()))?,
            16,
        )
        .map_err(|_| LocalHttpError::Protocol("chunk size overflow".into()))?;
        check_body_size(out.len().saturating_add(len))?;
        if len == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let trailer = reader
                    .read_crlf_line(MAX_TRAILER_BYTES, "HTTP trailers")
                    .await?;
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                check_limit(trailer_bytes, MAX_TRAILER_BYTES, "HTTP trailers")?;
                if trailer.is_empty() {
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                if !trailer.contains(&b':') {
                    return Err(LocalHttpError::Protocol("invalid HTTP trailer".into()));
                }
            }
        }
        reader.read_exact_into(len, &mut out).await?;
        if reader.next_byte().await? != b'\r' || reader.next_byte().await? != b'\n' {
            return Err(LocalHttpError::Protocol("invalid chunk terminator".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn decode_bytes(input: &[u8]) -> Result<String, LocalHttpError> {
        decode_chunked(&mut io::Cursor::new(&[][..]), input).await
    }

    async fn spawn_once(resp: Vec<u8>, hold: bool) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = s.read(&mut [0u8; 512]).await;
            let _ = s.write_all(&resp).await;
            if hold {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        (port, h)
    }

    #[test]
    fn loopback_host_validation() {
        assert!(
            validate_loopback_host("127.0.0.1").is_ok()
                && validate_loopback_host("localhost").is_ok()
        );
        assert!(matches!(
            validate_loopback_host("192.168.1.1"),
            Err(LocalHttpError::NonLoopback(_))
        ));
    }

    #[tokio::test]
    async fn chunked_decoding_validates_framing_trailers_and_budgets() {
        for raw in [
            b"2\r\nab\r\n0\r\n\r\n".as_slice(),
            b"2;foo=bar\r\nab\r\n0\r\nX-T: value\r\n\r\n".as_slice(),
        ] {
            for split in 0..=raw.len() {
                assert_eq!(
                    decode_chunked(&mut io::Cursor::new(&raw[split..]), &raw[..split])
                        .await
                        .unwrap(),
                    "ab"
                );
            }
        }
        for bad in [
            b"1\na\r\n".as_slice(),
            b"1\rXa\r\n",
            b"0\r\nBad-Trailer\r\n\r\n",
            b"-1\r\n",
            b"10000000000000000\r\n",
            b"1\r\naXX",
            b"2\r\na",
        ] {
            assert!(decode_bytes(bad).await.is_err());
        }
        assert!(matches!(
            decode_bytes(b"1000001\r\n").await,
            Err(LocalHttpError::ResourceLimit { .. })
        ));
        assert!(
            decode_bytes(&vec![b'f'; MAX_CHUNK_LINE_BYTES + 1])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn oversized_length_and_eof_truncation_are_controlled() {
        let mut big = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        big.resize(big.len() + crate::budgets::HTTP_BODY_BYTES + 1, b'x');
        for resp in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\nshort".to_vec(),
            big,
        ] {
            let (port, server) = spawn_once(resp, false).await;
            assert!(
                request_raw(port, "GET", "/", None, Duration::from_secs(2))
                    .await
                    .is_err()
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn content_length_response_does_not_wait_for_keepalive_close() {
        let body = r#"{"ok":true}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (port, server) = spawn_once(resp.into_bytes(), true).await;
        let val: Value = get_json(port, "/json/version", Duration::from_millis(500))
            .await
            .unwrap();
        assert_eq!(val["ok"], true);
        server.abort();
    }

    #[tokio::test]
    async fn get_json_retry_recovers_after_transient_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut stalled = Vec::new();
            for attempt in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = s.read(&mut [0u8; 512]).await;
                if attempt == 0 {
                    stalled.push(s);
                    continue;
                }
                let body = r#"{"status":"ok"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let val: Value = get_json_retry(port, "/health", Duration::from_millis(60))
            .await
            .unwrap();
        assert_eq!(val["status"], "ok");
        server.await.unwrap();
    }
}
