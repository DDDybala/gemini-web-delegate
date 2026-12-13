use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub const HARD_TIMEOUT_MS: u64 = 20_000;
pub const DEFAULT_TIMEOUT_MS: u64 = HARD_TIMEOUT_MS;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GuardError {
    #[error("call id is already active: {0}")]
    DuplicateCallId(String),
    #[error("execution was cancelled")]
    Cancelled,
    #[error("execution exceeded timeout of {timeout_ms} ms")]
    Timeout { timeout_ms: u64 },
}

#[derive(Clone, Default)]
pub struct ExecutionGuard {
    active: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl ExecutionGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, call_id: impl Into<String>) -> Result<CancellationToken, GuardError> {
        let id = call_id.into();
        let mut active = self.active.lock().expect("guard lock");
        if active.contains_key(&id) {
            return Err(GuardError::DuplicateCallId(id));
        }
        let token = CancellationToken::new();
        active.insert(id, token.clone());
        Ok(token)
    }

    pub fn cancel(&self, call_id: &str) -> bool {
        let Some(token) = self
            .active
            .lock()
            .expect("guard lock")
            .get(call_id)
            .cloned()
        else {
            return false;
        };
        token.cancel();
        true
    }

    pub fn cancel_all(&self) -> usize {
        let tokens: Vec<_> = self
            .active
            .lock()
            .expect("guard lock")
            .values()
            .cloned()
            .collect();
        for t in &tokens {
            t.cancel();
        }
        tokens.len()
    }

    pub fn remove(&self, call_id: &str) -> bool {
        self.active
            .lock()
            .expect("guard lock")
            .remove(call_id)
            .is_some()
    }

    pub async fn run_with_guard<F: Future>(
        &self,
        call_id: impl Into<String>,
        timeout_ms: u64,
        future: F,
    ) -> Result<F::Output, GuardError> {
        self.run_with_limit(call_id, timeout_ms.min(HARD_TIMEOUT_MS), future)
            .await
    }

    pub async fn run_with_limit<F: Future>(
        &self,
        call_id: impl Into<String>,
        timeout_ms: u64,
        future: F,
    ) -> Result<F::Output, GuardError> {
        let call_id = call_id.into();
        let token = self.register(call_id.clone())?;
        let res = tokio::select! {
            _ = token.cancelled() => Err(GuardError::Cancelled),
            timed = tokio::time::timeout(Duration::from_millis(timeout_ms), future) => timed.map_err(|_| GuardError::Timeout { timeout_ms }),
        };
        self.remove(&call_id);
        res
    }
}

pub fn truncate_utf8(input: &str, max_bytes: usize, hint: &str) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let hint = &hint[..floor_char_boundary(hint, max_bytes.min(hint.len()))];
    let end = floor_char_boundary(input, (max_bytes - hint.len()).min(input.len()));
    let mut out = String::with_capacity(end + hint.len());
    out.push_str(&input[..end]);
    out.push_str(hint);
    out
}

fn floor_char_boundary(text: &str, mut idx: usize) -> usize {
    while !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::time::Duration;

    use super::{ExecutionGuard, GuardError, truncate_utf8};

    #[test]
    fn truncates_chinese_at_utf8_boundaries_within_limit() {
        let input = "很长的中文字符串。".repeat(100);
        let output = truncate_utf8(&input, 32, "…[truncated]");
        assert!(output.len() <= 32);
        assert!(output.is_char_boundary(output.len()));
        assert!(output.ends_with("…[truncated]"));
    }

    #[tokio::test]
    async fn times_out_slow_execution() {
        let guard = ExecutionGuard::new();
        let result = guard
            .run_with_guard("timeout", 25, tokio::time::sleep(Duration::from_secs(1)))
            .await;
        assert_eq!(result, Err(GuardError::Timeout { timeout_ms: 25 }));
    }

    #[tokio::test]
    async fn external_cancel_stops_execution() {
        let guard = ExecutionGuard::new();
        let execution_guard = guard.clone();
        let task = tokio::spawn(async move {
            execution_guard
                .run_with_guard("cancel-me", 10_000, pending::<()>())
                .await
        });

        while !guard.cancel("cancel-me") {
            tokio::task::yield_now().await;
        }

        assert_eq!(task.await.unwrap(), Err(GuardError::Cancelled));
        assert!(!guard.cancel("cancel-me"));
    }
}
