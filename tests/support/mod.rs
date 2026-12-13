#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use gemlatch::local_http::get_json;
use gemlatch::tools::AgentTools;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener as TokioListener;
use tokio_tungstenite::tungstenite::Message;

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn http_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(body) = body {
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    } else {
        req.push_str("\r\n");
    }
    stream.write_all(req.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(rest)
    } else {
        rest.to_owned()
    };
    Ok((status, body))
}

fn decode_chunked(mut input: &str) -> String {
    let mut out = String::new();
    while let Some((size_hex, rest)) = input.split_once("\r\n") {
        let size = usize::from_str_radix(size_hex.trim(), 16).unwrap_or(0);
        if size == 0 || rest.len() < size {
            break;
        }
        out.push_str(&rest[..size]);
        input = rest[size..].strip_prefix("\r\n").unwrap_or("");
    }
    out
}

pub async fn mcp_post(port: u16, key: &str, body: &str) {
    let _ = mcp_post_resp(port, key, body).await;
}

pub async fn mcp_post_resp(port: u16, key: &str, body: &str) -> String {
    if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
        let req = format!(
            "POST /mcp/{key} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(req.as_bytes()).await;
        let mut sink = Vec::new();
        let _ = stream.read_to_end(&mut sink).await;
        return String::from_utf8_lossy(&sink).into_owned();
    }
    String::new()
}

/// TempDir whose `path()` is the sandboxed workspace root, so tests keep
/// writing fixtures inside the workspace while the allowlist sits outside it.
pub struct Workspace {
    pub _temp: TempDir,
    pub root: PathBuf,
}

impl Workspace {
    pub fn new() -> Self {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        Self { _temp: temp, root }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn allowlist_path(&self) -> PathBuf {
        self._temp.path().join("allowlist.toml")
    }

    pub fn with_default_tools() -> (Self, AgentTools) {
        let temp = Self::new();
        let allowlist = temp.allowlist_path();
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new(temp.path(), allowlist).unwrap();
        (temp, tools)
    }
}

impl std::ops::Deref for Workspace {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.root
    }
}

pub struct TestServer {
    pub _dir: TempDir,
    child: Child,
    pub port: u16,
    pub key: String,
}

impl TestServer {
    pub fn spawn(enable_delegate: bool, enable_shell: bool) -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let key_file = dir.path().join("secret.key");
        let port = free_port();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gemlatch"));
        cmd.args([
            "--root",
            root.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--allowlist",
            allowlist.to_str().unwrap(),
            "--key-file",
            key_file.to_str().unwrap(),
        ]);
        if enable_delegate {
            cmd.arg("--enable-delegate");
        }
        if enable_shell {
            cmd.arg("--enable-shell-exec");
        }
        let mut child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("gemlatch exited early with {status}");
            }
            if let Ok((200, _)) = http_request(port, "GET", "/health", &[], None) {
                break;
            }
            assert!(Instant::now() < deadline, "server did not become healthy");
            std::thread::sleep(Duration::from_millis(50));
        }
        let key = fs::read_to_string(&key_file).unwrap().trim().to_owned();
        Self {
            _dir: dir,
            child,
            port,
            key,
        }
    }

    pub fn rpc(&self, method: &str, params: Option<Value>) -> Value {
        let mut payload = json!({ "jsonrpc": "2.0", "id": 1, "method": method });
        if let Some(params) = params {
            payload["params"] = params;
        }
        let body = serde_json::to_string(&payload).unwrap();
        let (status, resp) = http_request(
            self.port,
            "POST",
            &format!("/mcp/{}", self.key),
            &[
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/event-stream"),
                ("MCP-Protocol-Version", "2025-11-25"),
            ],
            Some(&body),
        )
        .unwrap();
        assert_eq!(status, 200, "{resp}");
        serde_json::from_str(&resp).unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct GatewayGuard {
    pub _dir: TempDir,
    child: Child,
    pub port: u16,
    pub key: String,
}

impl GatewayGuard {
    pub async fn spawn(enable_delegate: bool) -> Self {
        Self::spawn_with_read_roots(enable_delegate, &[]).await
    }

    pub async fn spawn_with_read_roots(enable_delegate: bool, read_roots: &[String]) -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let key_file = dir.path().join("secret.key");
        let worktree_cache = dir.path().join("worktree-cache");
        fs::create_dir(&worktree_cache).unwrap();
        let port = free_port();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gemlatch"));
        cmd.args([
            "--root",
            root.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--allowlist",
            allowlist.to_str().unwrap(),
            "--key-file",
            key_file.to_str().unwrap(),
        ]);
        for rr in read_roots {
            cmd.args(["--read-root", rr]);
        }
        if enable_delegate {
            cmd.arg("--enable-delegate");
        }
        cmd.env("GEMLATCH_WORKTREE_CACHE", &worktree_cache);
        let mut child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("gateway exited early: {status}");
            }
            if get_json::<Value>(port, "/health", Duration::from_secs(1))
                .await
                .is_ok()
            {
                break;
            }
            assert!(Instant::now() < deadline, "gateway not ready");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let key = fs::read_to_string(&key_file).unwrap().trim().to_owned();
        Self {
            _dir: dir,
            child,
            port,
            key,
        }
    }

    pub async fn active_task_id(&self) -> Option<String> {
        let health: Value = get_json(self.port, "/health", Duration::from_secs(2))
            .await
            .unwrap();
        health["active_task_id"].as_str().map(str::to_owned)
    }

    pub fn runtime_dir(&self) -> PathBuf {
        self._dir
            .path()
            .join(".runtime")
            .join(self.port.to_string())
    }
}

impl Drop for GatewayGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn git_in(root: &Path, args: &[&str]) -> Vec<u8> {
    let result = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

pub fn isolated_repo(gateway: &GatewayGuard) -> PathBuf {
    let root = gateway._dir.path().join("root");
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn base() -> u8 { 1 }\n").unwrap();
    git_in(&root, &["init"]);
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-m", "test fixture"]);
    fs::write(root.join("src/lib.rs"), "pub fn base() -> u8 { 99 }\n").unwrap();
    fs::write(root.join("untracked.txt"), "local changes\n").unwrap();
    root
}

pub fn clean_isolated_repo(gateway: &GatewayGuard) -> PathBuf {
    let root = gateway._dir.path().join("root");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn base() -> u8 { 1 }\n").unwrap();
    git_in(&root, &["init"]);
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "-m", "clean fixture"]);
    root
}

pub fn cli_json(output: &Output, code: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

pub async fn run_cli(args: Vec<String>) -> Output {
    static POOL_SEQ: AtomicUsize = AtomicUsize::new(1);
    let seq = POOL_SEQ.fetch_add(1, Ordering::Relaxed);
    let pool_dir = std::env::temp_dir().join(format!(
        "gemlatch-e2e-pool-{}-{seq}",
        std::process::id()
    ));
    run_cli_with_pool(args, &pool_dir).await
}

pub async fn run_cli_with_pool(args: Vec<String>, pool_dir: &Path) -> Output {
    let pool_dir = pool_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_gemlatch"))
            .args(&args)
            .env("GEMLATCH_NO_NOTIFY", "1")
            .env("GEMLATCH_POOL_DIR", &pool_dir)
            .env_remove("GEMLATCH_MENTION")
            .env_remove("GEMLATCH_UI_MODE")
            .env_remove("GEMLATCH_WEB_MODEL")
            .env_remove("GEMLATCH_READY_TIMEOUT_SEC")
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

pub async fn run_cli_with_env(args: Vec<String>, envs: &[(&str, &str)]) -> Output {
    let owned: Vec<(String, String)> = envs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gemlatch"));
        cmd.args(&args)
            .env("GEMLATCH_NO_NOTIFY", "1")
            .env_remove("GEMLATCH_MENTION")
            .env_remove("GEMLATCH_UI_MODE")
            .env_remove("GEMLATCH_WEB_MODEL");
        for (k, v) in &owned {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    })
    .await
    .unwrap()
}

pub fn delegate_args(gw_port: u16, cdp_port: u16, extra: &[&str]) -> Vec<String> {
    let mut out = vec![
        "delegate".to_owned(),
        "--port".to_owned(),
        gw_port.to_string(),
        "--cdp-port".to_owned(),
        cdp_port.to_string(),
    ];
    out.extend(extra.iter().map(|s| (*s).to_owned()));
    out
}

pub fn cdp_tab(id: &str, title: &str, url: &str, ws_port: u16) -> Value {
    json!({
        "id": id,
        "type": "page",
        "title": title,
        "url": url,
        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/devtools/page/{id}")
    })
}

pub fn base_probe(url: &str) -> Value {
    json!({
        "url": url,
        "page_lang": "en",
        "ready_state": "complete",
        "logged_in": true,
        "login_redirect": false,
        "captcha_required": false,
        "rate_limited": false,
        "input_ready": true,
        "send_enabled": true,
        "generating": false,
        "approval_card_visible": false,
        "reply_count": 0,
        "last_reply_len": 0,
        "last_reply_fingerprint": 0,
        "last_reply_preview": "",
        "ui_mode": Value::Null,
        "web_model": Value::Null
    })
}

pub fn extract_task_id(text: &str) -> Option<String> {
    let (_, rest) = text.split_once("task_id=\"")?;
    let (tid, _) = rest.split_once('"')?;
    Some(tid.to_owned())
}

#[allow(clippy::result_large_err)]
pub async fn accept_ws_with_target_id(
    stream: tokio::net::TcpStream,
) -> Option<(
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    String,
)> {
    let mut target_id = String::new();
    let ws = tokio_tungstenite::accept_hdr_async(
        stream,
        |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
         resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
            if let Some(id) = req.uri().path().rsplit('/').next() {
                target_id = id.to_owned();
            }
            Ok(resp)
        },
    )
    .await
    .ok()?;
    Some((ws, target_id))
}

/// Spawns a mock Chrome CDP HTTP + WebSocket server.
/// `http_handler(req_line, ws_port)` returns `(content_type, body)`.
/// `ws_conn_factory(target_id)` returns a per-connection handler `FnMut(&Value) -> Option<Value>`
/// where returning `None` drops the response (simulating timeout/disconnect).
pub async fn spawn_cdp_mock<H, F, C>(http_handler: H, ws_conn_factory: F) -> u16
where
    H: Fn(&str, u16) -> (&'static str, String) + Send + Sync + 'static,
    F: Fn(String) -> C + Send + Sync + 'static,
    C: FnMut(&Value) -> Option<Value> + Send + 'static,
{
    let http_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let ws_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
    let ws_port = ws_listener.local_addr().unwrap().port();
    let http_handler = Arc::new(http_handler);
    let ws_conn_factory = Arc::new(ws_conn_factory);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = http_listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let req_line = req.lines().next().unwrap_or("");
            let (content_type, body) = http_handler(req_line, ws_port);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = ws_listener.accept().await else {
                break;
            };
            let factory = ws_conn_factory.clone();
            tokio::spawn(async move {
                let Some((mut ws, target_id)) = accept_ws_with_target_id(stream).await else {
                    return;
                };
                let mut handler = factory(target_id);
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let id = req["id"].as_u64().unwrap();
                    if let Some(result) = handler(&req) {
                        let resp = json!({ "id": id, "result": result }).to_string();
                        let _ = ws.send(Message::Text(resp.into())).await;
                    }
                }
            });
        }
    });

    http_port
}
