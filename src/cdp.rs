use crate::local_http::{LocalHttpError, get_json, put_json, request_raw};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("non-loopback WebSocket URL is forbidden: {0}")]
    NonLoopbackWs(String),
    #[error("HTTP discovery error: {0}")]
    Http(#[from] LocalHttpError),
    #[error("WebSocket error: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("CDP connection closed")]
    Closed,
    #[error("CDP call '{method}' timed out after {timeout_ms} ms")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("CDP protocol error: {0}")]
    Protocol(String),
    #[error("resource_limit: CDP {resource} exceeds {limit}")]
    ResourceLimit {
        resource: &'static str,
        limit: usize,
    },
    #[error("CDP JS exception: {0}")]
    JsException(String),
}
impl CdpError {
    pub(crate) fn is_connection_fault(&self) -> bool {
        matches!(self, Self::Closed | Self::Ws(_) | Self::Timeout { .. })
            || matches!(self, Self::Protocol(d) if ["Cannot find default execution context", "Execution context was destroyed", "Cannot find context with specified id", "Target closed", "Session closed", "Inspected target navigated or closed", "Promise was collected"].iter().any(|m| d.contains(m)))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: Option<String>,
}

pub async fn list_targets(cdp_port: u16, timeout: Duration) -> Result<Vec<CdpTarget>, CdpError> {
    Ok(get_json(cdp_port, "/json/list", timeout).await?)
}
pub async fn open_tab(cdp_port: u16, url: &str, timeout: Duration) -> Result<CdpTarget, CdpError> {
    let path = format!("/json/new?{url}");
    match put_json(cdp_port, &path, timeout).await {
        Ok(t) => Ok(t),
        Err(LocalHttpError::HttpStatus { status: 405, .. }) => {
            Ok(get_json(cdp_port, &path, timeout).await?)
        }
        Err(e) => Err(e.into()),
    }
}
async fn tab_action(
    cdp_port: u16,
    action: &str,
    target_id: &str,
    timeout: Duration,
) -> Result<(), CdpError> {
    if target_id.is_empty() || target_id.contains(['/', '?', '#', ' ']) {
        return Err(CdpError::Protocol(format!(
            "invalid target_id: {target_id}"
        )));
    }
    let r = request_raw(
        cdp_port,
        "GET",
        &format!("/json/{action}/{target_id}"),
        None,
        timeout,
    )
    .await?;
    if (200..300).contains(&r.status) {
        Ok(())
    } else {
        Err(LocalHttpError::HttpStatus {
            status: r.status,
            body: r.body,
        }
        .into())
    }
}
pub async fn activate_tab(
    cdp_port: u16,
    target_id: &str,
    timeout: Duration,
) -> Result<(), CdpError> {
    tab_action(cdp_port, "activate", target_id, timeout).await
}
pub async fn close_tab(cdp_port: u16, target_id: &str, timeout: Duration) -> Result<(), CdpError> {
    tab_action(cdp_port, "close", target_id, timeout).await
}
pub fn validate_loopback_ws(ws_url: &str) -> Result<(), CdpError> {
    let err = || CdpError::NonLoopbackWs(ws_url.to_owned());
    let uri: axum::http::Uri = ws_url.parse().map_err(|_| err())?;
    let auth = uri
        .authority()
        .filter(|_| uri.scheme_str() == Some("ws"))
        .ok_or_else(err)?;
    if auth.as_str().contains('@') || !matches!(auth.host(), "127.0.0.1" | "localhost") {
        Err(err())
    } else {
        Ok(())
    }
}

const OUTBOUND_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const EVENT_MESSAGE_BYTES: usize = 1024 * 1024;
const EVENT_CAPACITY: usize = 128;
const WS_PING_INTERVAL: Duration = Duration::from_secs(15);

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, CdpError>>>>>;
struct PendingRequest<'a> {
    id: u64,
    pending: &'a PendingMap,
}
impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if let Ok(mut m) = self.pending.lock() {
            m.remove(&self.id);
        }
    }
}
#[derive(Clone, Debug)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

pub struct CdpClient {
    ws_url: String,
    next_id: AtomicU64,
    bridge_ready: AtomicBool,
    tx: mpsc::Sender<(u64, String)>,
    pending: PendingMap,
    events_tx: broadcast::Sender<CdpEvent>,
    closed: CancellationToken,
    _reader: tokio::task::JoinHandle<()>,
    _writer: tokio::task::JoinHandle<()>,
}
impl CdpClient {
    pub async fn connect(ws_url: &str, connect_timeout: Duration) -> Result<Self, CdpError> {
        validate_loopback_ws(ws_url)?;
        let cfg = WebSocketConfig::default()
            .max_message_size(Some(crate::budgets::CDP_MESSAGE_BYTES))
            .max_frame_size(Some(crate::budgets::CDP_MESSAGE_BYTES));
        let (ws_stream, _) = tokio::time::timeout(
            connect_timeout,
            tokio_tungstenite::connect_async_with_config(ws_url, Some(cfg), false),
        )
        .await
        .map_err(|_| CdpError::Timeout {
            method: "connect".into(),
            timeout_ms: connect_timeout.as_millis() as u64,
        })??;
        let ((mut ws_sink, mut ws_source), (tx, mut rx), pending, (events_tx, _), closed) = (
            ws_stream.split(),
            mpsc::channel::<(u64, String)>(crate::budgets::CDP_PENDING),
            Arc::new(Mutex::new(HashMap::new())),
            broadcast::channel::<CdpEvent>(EVENT_CAPACITY),
            CancellationToken::new(),
        );
        let (wp, wc) = (pending.clone(), closed.clone());
        let writer = tokio::spawn(async move {
            let mut ping = tokio::time::interval(WS_PING_INTERVAL);
            ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ping.tick().await;
            let run = async {
                loop {
                    tokio::select! {
                        biased;
                        msg = rx.recv() => { let Some((id, text)) = msg else { break }; if wp.lock().is_ok_and(|m| m.contains_key(&id)) && ws_sink.send(Message::Text(text.into())).await.is_err() { break; } }
                        _ = ping.tick() => { if ws_sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; } }
                    }
                }
            };
            tokio::select! { biased; _ = wc.cancelled() => {}, _ = run => {} }
            wc.cancel();
            fail_all_pending(&wp, None);
        });
        let (rp, retx, rc) = (pending.clone(), events_tx.clone(), closed.clone());
        let reader = tokio::spawn(async move {
            let run = async {
                while let Some(item) = ws_source.next().await {
                    let msg = match item {
                        Ok(m) => m,
                        Err(tokio_tungstenite::tungstenite::Error::Capacity(_)) => {
                            fail_all_pending(
                                &rp,
                                Some(("incoming message bytes", crate::budgets::CDP_MESSAGE_BYTES)),
                            );
                            break;
                        }
                        Err(_) => break,
                    };
                    let text = match msg {
                        Message::Text(t) => t.to_string(),
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let Some(id) = val.get("id").and_then(Value::as_u64) else {
                        if text.len() <= EVENT_MESSAGE_BYTES
                            && let Some(m) = val.get("method").and_then(Value::as_str)
                        {
                            let _ = retx.send(CdpEvent {
                                method: m.to_owned(),
                                params: val.get("params").cloned().unwrap_or(Value::Null),
                            });
                        }
                        continue;
                    };
                    if let Some(w) = rp.lock().ok().and_then(|mut m| m.remove(&id)) {
                        let _ = w.send(match val.get("error") {
                            Some(e) => Err(CdpError::Protocol(e.to_string())),
                            None => Ok(val.get("result").cloned().unwrap_or(Value::Null)),
                        });
                    }
                }
            };
            tokio::select! { biased; _ = rc.cancelled() => {}, _ = run => {} }
            rc.cancel();
            fail_all_pending(&rp, None);
        });
        Ok(Self {
            ws_url: ws_url.to_owned(),
            next_id: AtomicU64::new(1),
            bridge_ready: AtomicBool::new(false),
            tx,
            pending,
            events_tx,
            closed,
            _reader: reader,
            _writer: writer,
        })
    }

    pub(crate) fn is_bridge_ready(&self) -> bool {
        self.bridge_ready.load(Ordering::Relaxed)
    }
    pub(crate) fn mark_bridge_ready(&self) {
        self.bridge_ready.store(true, Ordering::Relaxed);
    }
    pub(crate) fn reset_bridge_ready(&self) {
        self.bridge_ready.store(false, Ordering::Relaxed);
    }
    pub(crate) async fn reconnect_for_observation(
        &mut self,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        let u = self.ws_url.clone();
        self.reconnect_to(&u, timeout).await
    }
    pub(crate) async fn reconnect_to(
        &mut self,
        ws_url: &str,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        *self = Box::pin(Self::connect(ws_url, timeout)).await?;
        Ok(())
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let (id, (tx, rx)) = (
            self.next_id.fetch_add(1, Ordering::Relaxed),
            oneshot::channel(),
        );
        {
            let mut map = self.pending.lock().map_err(|_| CdpError::Closed)?;
            if self.closed.is_cancelled() {
                return Err(CdpError::Closed);
            }
            if map.len() >= crate::budgets::CDP_PENDING {
                return Err(CdpError::ResourceLimit {
                    resource: "concurrent requests",
                    limit: crate::budgets::CDP_PENDING,
                });
            }
            map.insert(id, tx);
        }
        let _req = PendingRequest {
            id,
            pending: &self.pending,
        };
        let payload = String::from_utf8(
            crate::budgets::encode_json(
                &json!({"id": id, "method": method, "params": params}),
                OUTBOUND_MESSAGE_BYTES,
            )
            .map_err(|_| CdpError::ResourceLimit {
                resource: "outgoing message bytes",
                limit: OUTBOUND_MESSAGE_BYTES,
            })?,
        )
        .expect("JSON UTF-8");
        self.tx.try_send((id, payload)).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => CdpError::ResourceLimit {
                resource: "send queue",
                limit: crate::budgets::CDP_PENDING,
            },
            mpsc::error::TrySendError::Closed(_) => CdpError::Closed,
        })?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => Err(CdpError::Timeout {
                method: method.to_owned(),
                timeout_ms: timeout.as_millis() as u64,
            }),
        }
    }
    async fn call_ok(&self, method: &str, params: Value, secs: u64) -> Result<(), CdpError> {
        self.call(method, params, Duration::from_secs(secs))
            .await
            .map(|_| ())
    }
    pub async fn navigate(&self, url: &str) -> Result<Value, CdpError> {
        self.reset_bridge_ready();
        self.call(
            "Page.navigate",
            json!({"url": url}),
            Duration::from_secs(10),
        )
        .await
    }
    pub async fn add_script_on_new_document(&self, source: &str) -> Result<(), CdpError> {
        self.call_ok(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": source}),
            5,
        )
        .await
    }
    pub async fn add_binding(&self, name: &str) -> Result<(), CdpError> {
        self.call_ok("Runtime.addBinding", json!({"name": name}), 5)
            .await
    }
    pub async fn enable_network(&self, enabled: bool) -> Result<(), CdpError> {
        self.call_ok(
            if enabled {
                "Network.enable"
            } else {
                "Network.disable"
            },
            json!({}),
            3,
        )
        .await
    }
    pub async fn bring_to_front(&self) -> Result<(), CdpError> {
        self.call_ok("Page.bringToFront", json!({}), 5).await
    }
    pub async fn insert_text(&self, text: &str) -> Result<(), CdpError> {
        self.call_ok("Input.insertText", json!({"text": text}), 10)
            .await
    }
    pub async fn set_intercept_file_chooser_dialog(&self, enabled: bool) -> Result<(), CdpError> {
        self.call_ok(
            "Page.setInterceptFileChooserDialog",
            json!({"enabled": enabled}),
            5,
        )
        .await
    }
    pub async fn set_file_input_files_by_backend_node(
        &self,
        id: i64,
        files: &[String],
    ) -> Result<(), CdpError> {
        self.call_ok(
            "DOM.setFileInputFiles",
            json!({"backendNodeId": id, "files": files}),
            10,
        )
        .await
    }
    pub async fn set_file_input_files_by_node(
        &self,
        id: i64,
        files: &[String],
    ) -> Result<(), CdpError> {
        self.call_ok(
            "DOM.setFileInputFiles",
            json!({"nodeId": id, "files": files}),
            10,
        )
        .await
    }
    pub async fn emulate_focus(&self, enabled: bool) -> Result<(), CdpError> {
        self.call_ok(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled": enabled}),
            5,
        )
        .await
    }
    pub async fn set_web_lifecycle_active(&self) -> Result<(), CdpError> {
        self.call_ok("Page.setWebLifecycleState", json!({"state": "active"}), 5)
            .await
    }
    pub async fn reload_ignore_cache(&self) -> Result<(), CdpError> {
        self.reset_bridge_ready();
        self.call_ok("Page.reload", json!({"ignoreCache": true}), 10)
            .await
    }

    pub async fn eval_json(&self, expression: &str) -> Result<Value, CdpError> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
                Duration::from_secs(10),
            )
            .await?;
        if let Some(d) = res.get("exceptionDetails") {
            return Err(CdpError::JsException(d.to_string()));
        }
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }
    pub async fn press_key(&self, key: &str, code: &str, key_code: i64) -> Result<(), CdpError> {
        let ev = |kind: &str, cr: bool| {
            let mut v = json!({"type": kind, "key": key, "code": code, "windowsVirtualKeyCode": key_code, "nativeVirtualKeyCode": key_code});
            if cr {
                v["text"] = "\r".into();
                v["unmodifiedText"] = "\r".into();
            }
            v
        };
        self.call_ok("Input.dispatchKeyEvent", ev("rawKeyDown", false), 5)
            .await?;
        if key == "Enter" {
            self.call_ok("Input.dispatchKeyEvent", ev("char", true), 5)
                .await?;
        }
        self.call_ok("Input.dispatchKeyEvent", ev("keyUp", false), 5)
            .await
    }
    async fn press_and_release(&self, x: f64, y: f64, timeout: Duration) -> Result<(), CdpError> {
        let p = self
            .call(
                "Input.dispatchMouseEvent",
                json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1}),
                timeout,
            )
            .await;
        let r = self
            .call(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1}),
                timeout,
            )
            .await;
        p?;
        r.map(|_| ())
    }
    #[doc(hidden)]
    pub async fn mouse_click_with_timeout(
        &self,
        x: f64,
        y: f64,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        let mv = json!({"type": "mouseMoved", "x": x, "y": y});
        if let Err(CdpError::Timeout { .. }) = self
            .call("Input.dispatchMouseEvent", mv.clone(), timeout)
            .await
        {
            tokio::time::sleep(Duration::from_millis(150)).await;
            self.call("Input.dispatchMouseEvent", mv, timeout).await?;
        }
        self.press_and_release(x, y, timeout).await
    }
    pub async fn mouse_click(&self, x: f64, y: f64) -> Result<(), CdpError> {
        self.mouse_click_with_timeout(x, y, Duration::from_secs(10))
            .await
    }
    pub async fn click_point(&self, x: f64, y: f64) -> Result<(), CdpError> {
        self.press_and_release(x, y, Duration::from_secs(10)).await
    }
    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }
    pub async fn wait_for_event(
        &self,
        rx: &mut broadcast::Receiver<CdpEvent>,
        method: &str,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let dl = tokio::time::Instant::now() + timeout;
        loop {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return Err(CdpError::Timeout {
                    method: method.to_owned(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            match tokio::time::timeout(rem, rx.recv()).await {
                Ok(Ok(ev)) if ev.method == method => return Ok(ev.params),
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => return Err(CdpError::Closed),
                Err(_) => {
                    return Err(CdpError::Timeout {
                        method: method.to_owned(),
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
            }
        }
    }
    pub async fn query_selector_node_id(&self, selector: &str) -> Result<Option<i64>, CdpError> {
        let root_id = self
            .call(
                "DOM.getDocument",
                json!({"depth": 0}),
                Duration::from_secs(5),
            )
            .await?
            .pointer("/root/nodeId")
            .and_then(Value::as_i64)
            .ok_or_else(|| CdpError::Protocol("DOM.getDocument missing root.nodeId".into()))?;
        Ok(self
            .call(
                "DOM.querySelector",
                json!({"nodeId": root_id, "selector": selector}),
                Duration::from_secs(5),
            )
            .await?
            .get("nodeId")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0))
    }
}

#[cfg(test)]
mod p0_cdp_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    #[tokio::test]
    async fn cdp_focus_emulation_lifecycle_and_reload_send_expected_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let mut seen = Vec::new();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap().to_owned();
                let params = req["params"].clone();
                seen.push((method, params));
                let resp = serde_json::json!({ "id": id, "result": {} });
                ws.send(Message::Text(resp.to_string().into()))
                    .await
                    .unwrap();
                if seen.len() == 4 {
                    break;
                }
            }
            seen
        });

        let client = CdpClient::connect(
            &format!("ws://{addr}/devtools/page/test"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        client.emulate_focus(true).await.unwrap();
        client.set_web_lifecycle_active().await.unwrap();
        client.reload_ignore_cache().await.unwrap();
        client.emulate_focus(false).await.unwrap();

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(
            seen[0],
            (
                "Emulation.setFocusEmulationEnabled".into(),
                serde_json::json!({ "enabled": true })
            )
        );
        assert_eq!(
            seen[1],
            (
                "Page.setWebLifecycleState".into(),
                serde_json::json!({ "state": "active" })
            )
        );
        assert_eq!(
            seen[2],
            (
                "Page.reload".into(),
                serde_json::json!({ "ignoreCache": true })
            )
        );
        assert_eq!(
            seen[3],
            (
                "Emulation.setFocusEmulationEnabled".into(),
                serde_json::json!({ "enabled": false })
            )
        );
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.closed.cancel();
        self._reader.abort();
        self._writer.abort();
    }
}

fn fail_all_pending(pending: &PendingMap, limit: Option<(&'static str, usize)>) {
    if let Ok(mut map) = pending.lock() {
        for (_, waiter) in map.drain() {
            let err = match limit {
                Some((resource, limit)) => CdpError::ResourceLimit { resource, limit },
                None => CdpError::Closed,
            };
            let _ = waiter.send(Err(err));
        }
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn oversized_outgoing_payload_releases_pending_slot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = websocket.next().await {
                if let Message::Text(text) = message {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    websocket
                        .send(Message::Text(
                            json!({"id":value["id"],"result":{"ok":true}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }
            }
        });
        let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(3))
            .await
            .unwrap();
        let result = client
            .call(
                "oversized",
                json!({"data":"x".repeat(OUTBOUND_MESSAGE_BYTES)}),
                Duration::from_secs(1),
            )
            .await;
        assert!(matches!(
            result,
            Err(CdpError::ResourceLimit {
                resource: "outgoing message bytes",
                ..
            })
        ));
        assert!(client.pending.lock().unwrap().is_empty());
        assert_eq!(
            client
                .call("valid", Value::Null, Duration::from_secs(3))
                .await
                .unwrap()["ok"],
            true
        );
        drop(client);
        peer.abort();
    }

    #[tokio::test]
    async fn incoming_websocket_limit_is_structured_and_oversized_events_do_not_drop_connection() {
        for event in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let request = websocket.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
                if event {
                    let oversized = json!({"method":"Runtime.event","params":{"data":"x".repeat(EVENT_MESSAGE_BYTES)}});
                    let _ = websocket
                        .send(Message::Text(oversized.to_string().into()))
                        .await;
                    let ok = json!({"id":request["id"],"result":{"ok":true}});
                    let _ = websocket.send(Message::Text(ok.to_string().into())).await;
                } else {
                    let body = json!({"id":request["id"],"result":{"data":"x".repeat(crate::budgets::CDP_MESSAGE_BYTES)}});
                    let _ = websocket.send(Message::Text(body.to_string().into())).await;
                }
            });
            let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(3))
                .await
                .unwrap();
            let result = client
                .call("trigger", Value::Null, Duration::from_secs(5))
                .await;
            if event {
                assert_eq!(result.unwrap()["ok"], true);
            } else {
                assert!(
                    matches!(result, Err(CdpError::ResourceLimit { .. })),
                    "{result:?}"
                );
            }
            assert!(client.pending.lock().unwrap().is_empty());
            drop(client);
            peer.await.unwrap();
        }
    }

    #[tokio::test]
    async fn pending_capacity_and_cancelled_calls_are_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while websocket.next().await.is_some() {}
        });
        let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(3))
            .await
            .unwrap();
        let mut receivers = Vec::new();
        for id in 100..100 + crate::budgets::CDP_PENDING as u64 {
            let (tx, rx) = oneshot::channel();
            client.pending.lock().unwrap().insert(id, tx);
            receivers.push(rx);
        }
        assert!(matches!(
            client
                .call("full", Value::Null, Duration::from_secs(1))
                .await,
            Err(CdpError::ResourceLimit {
                resource: "concurrent requests",
                ..
            })
        ));
        client.pending.lock().unwrap().clear();
        assert!(matches!(
            client
                .call("timeout", Value::Null, Duration::from_millis(20))
                .await,
            Err(CdpError::Timeout { .. })
        ));
        assert!(client.pending.lock().unwrap().is_empty());
        let cancelled = client.call("cancelled", Value::Null, Duration::from_secs(10));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), cancelled)
                .await
                .is_err()
        );
        assert!(client.pending.lock().unwrap().is_empty());
        drop(client);
        peer.abort();
    }
}
