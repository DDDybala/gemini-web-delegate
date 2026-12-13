use super::session::TaskEnvelope;
use crate::{
    cdp::{CdpClient, CdpError},
    gemini_dom::{DomError, DomSelectors, PageProbe, probe_page, probe_page_with_reply},
    local_http::{LocalHttpError, get_json, is_transient_error},
};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const GRACE: Duration = Duration::from_secs(15);
const INITIAL_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_TIMEOUT: Duration = Duration::from_millis(2500);
const BACKOFF: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

pub(super) struct Observation<T> {
    pub(super) value: T,
    pub(super) recovered: bool,
}
pub(super) fn is_transient_http(err: &LocalHttpError, all_5xx: bool) -> bool {
    is_transient_error(err, all_5xx)
}

fn retry_wait_path(path: &str, max_ms: u64) -> String {
    let Some((base, q)) = path.split_once('?') else {
        return path.to_owned();
    };
    let rw: Vec<String> = q
        .split('&')
        .map(|p| {
            match p
                .strip_prefix("timeout_ms=")
                .and_then(|v| v.parse::<u64>().ok())
            {
                Some(ms) if ms > max_ms => format!("timeout_ms={max_ms}"),
                _ => p.to_owned(),
            }
        })
        .collect();
    format!("{base}?{}", rw.join("&"))
}

pub(super) async fn observe_task_owned(
    port: u16,
    path: String,
) -> Result<Observation<TaskEnvelope>, LocalHttpError> {
    observe_task(port, &path).await
}
pub(super) async fn observe_task(
    port: u16,
    path: &str,
) -> Result<Observation<TaskEnvelope>, LocalHttpError> {
    let wait_ms = path
        .split_once('?')
        .and_then(|(_, q)| {
            q.split('&')
                .find_map(|p| p.strip_prefix("timeout_ms=")?.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let (initial, grace, retry_path) = (
        Duration::from_millis(wait_ms.saturating_add(1500).max(3000)),
        Duration::from_millis(wait_ms.saturating_add(15000).max(15000)),
        retry_wait_path(path, 1500),
    );
    let run = async {
        let mut res = timeout(initial, get_json(port, path, initial))
            .await
            .unwrap_or(Err(LocalHttpError::Timeout(initial.as_millis() as u64)));
        let mut recovered = false;
        for &delay in &BACKOFF {
            if !res
                .as_ref()
                .err()
                .is_some_and(|e| is_transient_http(e, false))
            {
                break;
            }
            sleep(delay).await;
            res = timeout(RETRY_TIMEOUT, get_json(port, &retry_path, RETRY_TIMEOUT))
                .await
                .unwrap_or(Err(LocalHttpError::Timeout(
                    RETRY_TIMEOUT.as_millis() as u64
                )));
            recovered = true;
        }
        res.map(|value| Observation { value, recovered })
    };
    Box::pin(timeout(grace, run))
        .await
        .unwrap_or(Err(LocalHttpError::Timeout(grace.as_millis() as u64)))
}

pub(super) async fn observe_page(
    cdp: &mut CdpClient,
    sel: &DomSelectors,
) -> Result<Observation<PageProbe>, DomError> {
    let obs = observe_cdp(cdp, sel, false).await?;
    Ok(Observation {
        value: obs.value.0,
        recovered: obs.recovered,
    })
}
pub(super) async fn observe_reply(
    cdp: &mut CdpClient,
    sel: &DomSelectors,
) -> Result<Observation<(PageProbe, String)>, DomError> {
    observe_cdp(cdp, sel, true).await
}

async fn probe_once(
    cdp: &mut CdpClient,
    sel: &DomSelectors,
    reply: bool,
    reconnect: bool,
    limit: Duration,
) -> Result<(PageProbe, String), DomError> {
    let fut = async {
        if reconnect {
            cdp.reconnect_for_observation(limit).await?;
        }
        if reply {
            probe_page_with_reply(cdp, sel).await
        } else {
            probe_page(cdp, sel).await.map(|p| (p, String::new()))
        }
    };
    timeout(limit, fut).await.unwrap_or_else(|_| {
        Err(DomError::Cdp(CdpError::Timeout {
            method: "Runtime.evaluate".into(),
            timeout_ms: limit.as_millis() as u64,
        }))
    })
}
async fn observe_cdp(
    cdp: &mut CdpClient,
    sel: &DomSelectors,
    reply: bool,
) -> Result<Observation<(PageProbe, String)>, DomError> {
    let run = async {
        let mut res = probe_once(cdp, sel, reply, false, INITIAL_TIMEOUT).await;
        let mut recovered = false;
        for &delay in &BACKOFF {
            if !res
                .as_ref()
                .err()
                .is_some_and(|e| matches!(e, DomError::Cdp(c) if c.is_connection_fault()))
            {
                break;
            }
            sleep(delay).await;
            res = probe_once(cdp, sel, reply, true, RETRY_TIMEOUT).await;
            recovered = true;
        }
        res.map(|value| Observation { value, recovered })
    };
    Box::pin(timeout(GRACE, run)).await.unwrap_or_else(|_| {
        Err(DomError::Cdp(CdpError::Timeout {
            method: "Runtime.evaluate".into(),
            timeout_ms: GRACE.as_millis() as u64,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Instant,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tokio_tungstenite::tungstenite::Message;
    #[tokio::test]
    async fn cdp_reconnects_after_a_dropped_observation() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/devtools/page/original", l.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            for ok in [false, true] {
                let (s, _) = l.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
                let Message::Text(f) = ws.next().await.unwrap().unwrap() else {
                    panic!()
                };
                let req: Value = serde_json::from_str(&f).unwrap();
                assert_eq!(req["method"], "Runtime.evaluate");
                if !ok {
                    ws.close(None).await.unwrap();
                    continue;
                }
                ws.send(Message::Text(json!({"id": req["id"], "result": {"result": {"value": PageProbe { url: "https://gemini.google.com/app/original".into(), approval_card_visible: true, ..Default::default() }}}}).to_string().into())).await.unwrap();
            }
        });
        let mut c = CdpClient::connect(&url, INITIAL_TIMEOUT).await.unwrap();
        let obs = observe_page(&mut c, &DomSelectors).await.unwrap();
        assert!(
            obs.recovered
                && obs.value.approval_card_visible
                && obs.value.url == "https://gemini.google.com/app/original"
        );
        srv.await.unwrap();
    }
    #[tokio::test]
    async fn stalled_cdp_observation_stops_after_three_reconnects() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/devtools/page/original", l.local_addr().unwrap());
        let attempts = AtomicUsize::new(0);
        let srv = async {
            let mut stalled = Vec::new();
            loop {
                let (s, _) = l.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
                let Message::Text(f) = ws.next().await.unwrap().unwrap() else {
                    panic!()
                };
                assert_eq!(
                    serde_json::from_str::<Value>(&f).unwrap()["method"],
                    "Runtime.evaluate"
                );
                attempts.fetch_add(1, Ordering::Relaxed);
                stalled.push(ws);
            }
        };
        let cli = async {
            let mut c = CdpClient::connect(&url, INITIAL_TIMEOUT).await.unwrap();
            let st = Instant::now();
            assert!(matches!(
                observe_page(&mut c, &DomSelectors).await,
                Err(DomError::Cdp(CdpError::Timeout {
                    timeout_ms: 2500,
                    ..
                }))
            ));
            assert!(st.elapsed() <= GRACE);
        };
        tokio::select! { _ = srv => panic!(), _ = cli => {} }
        assert_eq!(attempts.load(Ordering::Relaxed), 4);
    }
    #[tokio::test]
    async fn gateway_retries_a_truncated_get_response() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (port, path) = (
            l.local_addr().unwrap().port(),
            "/local/tasks/task-test/wait",
        );
        let srv = tokio::spawn(async move {
            let body = json!({"seq": 1, "task": {"task_id": "task-test", "mode": "new", "status": "pending", "prompt": "Test", "created_at": "", "updated_at": ""}, "mcp_heartbeat": {"in_flight_calls": 0, "total_calls_for_task": 0, "recent_tools": []}}).to_string();
            for complete in [false, true] {
                let (mut s, _) = l.accept().await.unwrap();
                let mut b = [0; 1024];
                let n = s.read(&mut b).await.unwrap();
                assert!(
                    std::str::from_utf8(&b[..n])
                        .unwrap()
                        .starts_with(&format!("GET {path} HTTP/1.1\r\n"))
                );
                let p = if complete { body.as_str() } else { "{" };
                s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{p}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            }
        });
        let obs = observe_task(port, path).await.unwrap();
        assert!(obs.recovered && obs.value.task.task_id == "task-test");
        srv.await.unwrap();
    }
}
