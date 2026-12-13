use super::{AppResult, KEY_LENGTH};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{
        HeaderMap, Method, StatusCode,
        header::{CONTENT_LENGTH, HOST},
        uri::Authority,
    },
    middleware::Next,
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    fs,
    io::{self, Write},
    net::SocketAddr,
    path::Path,
    sync::Arc,
};
use subtle::ConstantTimeEq;
use tempfile::NamedTempFile;

// Intentionally no Debug/Display so secret keys are never logged.
pub(super) struct SecretKey(pub(super) [u8; KEY_LENGTH]);
impl SecretKey {
    pub(super) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("canonical base64 key")
    }
    fn parse(text: &str) -> AppResult<Self> {
        let text = text.trim_end_matches(['\r', '\n']);
        let invalid = || {
            io::Error::other(
                "key file must contain a canonical 43-character URL-safe base64 256-bit key",
            )
        };
        if text.len() != KEY_LENGTH {
            return Err(invalid().into());
        }
        let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| invalid())?;
        if bytes.len() != 32 || URL_SAFE_NO_PAD.encode(&bytes) != text {
            return Err(invalid().into());
        }
        Ok(Self(text.as_bytes().try_into().map_err(|_| invalid())?))
    }
    fn generate() -> Self {
        let mut r = [0u8; 32];
        rand::fill(&mut r);
        Self(
            URL_SAFE_NO_PAD
                .encode(r)
                .as_bytes()
                .try_into()
                .expect("43 chars"),
        )
    }
    pub(super) fn matches(&self, candidate: &str) -> bool {
        let mut recv = [0u8; KEY_LENGTH];
        for (i, b) in recv.iter_mut().enumerate() {
            *b = candidate.as_bytes().get(i).copied().unwrap_or(0);
        }
        bool::from(recv.ct_eq(&self.0) & (candidate.len() as u64).ct_eq(&(KEY_LENGTH as u64)))
    }
}

pub(super) fn load_key(path: &Path, rotate: bool) -> AppResult<SecretKey> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_file() => {
            return Err(io::Error::other(
                "key file must be a regular file, not a symlink or directory",
            )
            .into());
        }
        Ok(_) if !rotate => return SecretKey::parse(&fs::read_to_string(path)?),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let key = SecretKey::generate();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(&key.0)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    if rotate {
        tmp.persist(path).map_err(|e| e.error)?;
    } else if let Err(e) = tmp.persist_noclobber(path) {
        if e.error.kind() == io::ErrorKind::AlreadyExists {
            return load_key(path, false);
        }
        return Err(e.error.into());
    }
    Ok(key)
}

#[derive(Clone)]
pub(super) struct McpAuthState {
    pub(super) key: Arc<SecretKey>,
    pub(super) max_body_bytes: usize,
}

pub(super) async fn authenticate_mcp(
    State(auth): State<McpAuthState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if !auth
        .key
        .matches(req.uri().path().strip_prefix("/mcp/").unwrap_or(""))
    {
        return Err(StatusCode::NOT_FOUND);
    }
    if let Some(v) = req.headers().get("mcp-protocol-version")
        && !matches!(v.to_str(), Ok("2025-11-25" | "2025-03-26"))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    if matches!(*req.method(), Method::POST | Method::PUT | Method::PATCH) {
        if let Some(len) = req
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<usize>().ok())
            && len > auth.max_body_bytes
        {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let (parts, body) = req.into_parts();
        let bytes = axum::body::to_bytes(body, auth.max_body_bytes)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        return Ok(next
            .run(Request::from_parts(parts, axum::body::Body::from(bytes)))
            .await);
    }
    Ok(next.run(req).await)
}

pub(super) fn local_headers(headers: &HeaderMap) -> bool {
    if [
        "cf-connecting-ip",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-real-ip",
        "true-client-ip",
        "via",
        "forwarded",
        "origin",
    ]
    .iter()
    .any(|n| headers.contains_key(*n))
    {
        return false;
    }
    headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<Authority>().ok())
        .is_some_and(|a| matches!(a.host(), "127.0.0.1" | "localhost"))
}

pub(super) async fn local_only(req: Request, next: Next) -> Result<Response, StatusCode> {
    if !req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(p)| p.ip().is_loopback())
        || !local_headers(req.headers())
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}
