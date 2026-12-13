use crate::{
    exec::AllowlistExecutor,
    process::{Capture, CaptureMode, platform},
    redact::{Redactor, TextKind},
    sandbox::strip_verbatim_prefix,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::Notify,
};
use tokio_util::sync::CancellationToken;

const JOB_CAPTURE_BYTES: usize = 64 * 1024;
const RECENT_TAIL_BYTES: usize = 2 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncJobStatus {
    Running,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
}

struct JobBuffers {
    stdout: Capture,
    stderr: Capture,
    rendered: Option<(String, String)>,
    status: AsyncJobStatus,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    done: bool,
}
struct JobHandle {
    job_id: String,
    preset: String,
    started: Instant,
    log_path: PathBuf,
    redactor: Arc<Redactor>,
    cancel: CancellationToken,
    notify: Arc<Notify>,
    state: Arc<Mutex<JobBuffers>>,
}

#[derive(Clone, Default)]
pub struct AsyncJobManager {
    jobs: Arc<Mutex<HashMap<String, Arc<JobHandle>>>>,
}

impl AsyncJobManager {
    pub fn new() -> Self {
        Self::default()
    }
    fn get_handle(&self, id: &str) -> Result<Arc<JobHandle>, String> {
        self.jobs
            .lock()
            .map_err(|_| "job table poisoned".to_owned())?
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown job_id: {id}"))
    }
    async fn wait_until_done(handle: &JobHandle, dur: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let notified = handle.notify.notified();
            if handle
                .state
                .lock()
                .map_err(|_| "job state poisoned".to_owned())?
                .done
            {
                break;
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() || tokio::time::timeout(rem, notified).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    pub fn start_job(
        &self,
        executor: &AllowlistExecutor,
        active_root: &std::path::Path,
        preset: &str,
        args: &[String],
        subpath: Option<&str>,
        timeout_sec: Option<u64>,
    ) -> Result<Value, String> {
        let prepared = executor
            .prepare_command(preset, args, subpath)
            .map_err(|e| e.to_string())?;
        let timeout_sec = timeout_sec.unwrap_or(900).clamp(5, 1800);
        let log_dir = strip_verbatim_prefix(active_root)
            .join(".mcp-trash")
            .join("jobs");
        fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
        let job_id = format!(
            "job_{}_{:08x}",
            crate::runtime_state::unix_now(),
            rand::random::<u32>()
        );
        let log_path = log_dir.join(format!("{job_id}.log"));
        let log_file = Arc::new(Mutex::new(
            OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&log_path)
                .map_err(|e| e.to_string())?,
        ));
        let clean_cwd = strip_verbatim_prefix(&prepared.workdir);
        let mut command = prepared.to_tokio_command();
        command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, mut tree) = platform::spawn(&mut command).map_err(|e| e.to_string())?;
        let (stdout_pipe, stderr_pipe) = (
            child.stdout.take().ok_or("missing stdout pipe")?,
            child.stderr.take().ok_or("missing stderr pipe")?,
        );
        let (redactor, cancel, notify) = (
            executor.redactor().clone(),
            CancellationToken::new(),
            Arc::new(Notify::new()),
        );
        let state = Arc::new(Mutex::new(JobBuffers {
            stdout: Capture::new(JOB_CAPTURE_BYTES, CaptureMode::HeadTail),
            stderr: Capture::new(JOB_CAPTURE_BYTES, CaptureMode::HeadTail),
            rendered: None,
            status: AsyncJobStatus::Running,
            exit_code: None,
            timed_out: false,
            cancelled: false,
            done: false,
        }));
        let handle = Arc::new(JobHandle {
            job_id: job_id.clone(),
            preset: preset.to_owned(),
            started: Instant::now(),
            log_path: log_path.clone(),
            redactor: redactor.clone(),
            cancel: cancel.clone(),
            notify: notify.clone(),
            state: state.clone(),
        });
        self.jobs
            .lock()
            .map_err(|_| "job table poisoned".to_owned())?
            .insert(job_id.clone(), handle);
        tokio::spawn(async move {
            let out_task = tokio::spawn(pump_stream(
                stdout_pipe,
                state.clone(),
                true,
                log_file.clone(),
                redactor.clone(),
            ));
            let err_task = tokio::spawn(pump_stream(
                stderr_pipe,
                state.clone(),
                false,
                log_file,
                redactor,
            ));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_sec);
            let (timed_out, cancelled, exit_code) = tokio::select! {
                biased;
                _ = cancel.cancelled() => { let _ = tree.terminate(); let _ = child.start_kill(); (false, true, tokio::time::timeout(Duration::from_secs(3), child.wait()).await.ok().and_then(Result::ok).and_then(|s| s.code())) }
                _ = tokio::time::sleep_until(deadline) => { let _ = tree.terminate(); let _ = child.start_kill(); (true, false, tokio::time::timeout(Duration::from_secs(3), child.wait()).await.ok().and_then(Result::ok).and_then(|s| s.code())) }
                res = child.wait() => { let _ = tree.terminate(); (false, false, res.ok().and_then(|s| s.code())) }
            };
            let _ = tokio::time::timeout(Duration::from_secs(3), out_task).await;
            let _ = tokio::time::timeout(Duration::from_secs(3), err_task).await;
            if let Ok(mut b) = state.lock() {
                (b.exit_code, b.timed_out, b.cancelled, b.done) =
                    (exit_code, timed_out, cancelled, true);
                b.status = if cancelled {
                    AsyncJobStatus::Cancelled
                } else if timed_out {
                    AsyncJobStatus::TimedOut
                } else if exit_code == Some(0) {
                    AsyncJobStatus::Completed
                } else {
                    AsyncJobStatus::Failed
                };
            }
            notify.notify_waiters();
        });
        Ok(
            json!({ "ok": true, "job_id": job_id, "status": "running", "preset": preset, "cwd": clean_cwd.display().to_string(), "timeout_sec": timeout_sec, "log_path": log_path.display().to_string() }),
        )
    }

    pub async fn wait_job(&self, job_id: &str, max_wait_sec: Option<u64>) -> Result<Value, String> {
        let handle = self.get_handle(job_id)?;
        Self::wait_until_done(
            &handle,
            Duration::from_secs(max_wait_sec.unwrap_or(20).clamp(1, 25)),
        )
        .await?;
        let elapsed_ms = handle.started.elapsed().as_millis() as u64;
        let mut g = handle
            .state
            .lock()
            .map_err(|_| "job state poisoned".to_owned())?;
        if !g.done {
            return Ok(json!({
                "ok": true, "job_id": handle.job_id, "preset": handle.preset, "status": "running", "elapsed_ms": elapsed_ms,
                "recent_stdout_tail": handle.redactor.redact(TextKind::Output, &g.stdout.recent_tail(RECENT_TAIL_BYTES)),
                "recent_stderr_tail": handle.redactor.redact(TextKind::Output, &g.stderr.recent_tail(RECENT_TAIL_BYTES)),
                "next_action": "Job is still running. Call wait_job_step again to continue waiting.",
            }));
        }
        if g.rendered.is_none() {
            let (o, _) = std::mem::replace(
                &mut g.stdout,
                Capture::new(JOB_CAPTURE_BYTES, CaptureMode::HeadTail),
            )
            .finish();
            let (e, _) = std::mem::replace(
                &mut g.stderr,
                Capture::new(JOB_CAPTURE_BYTES, CaptureMode::HeadTail),
            )
            .finish();
            g.rendered = Some((
                handle.redactor.redact(TextKind::Output, &o),
                handle.redactor.redact(TextKind::Output, &e),
            ));
        }
        let (stdout, stderr) = g.rendered.as_ref().expect("rendered output");
        Ok(json!({
            "ok": g.status == AsyncJobStatus::Completed, "job_id": handle.job_id, "preset": handle.preset,
            "status": g.status, "exit_code": g.exit_code, "elapsed_ms": elapsed_ms, "timed_out": g.timed_out,
            "cancelled": g.cancelled, "stdout": stdout, "stderr": stderr, "log_path": handle.log_path.display().to_string(), "next_action": "done",
        }))
    }

    pub async fn cancel_job(&self, job_id: &str) -> Result<Value, String> {
        let h = self.get_handle(job_id)?;
        h.cancel.cancel();
        Self::wait_until_done(&h, Duration::from_secs(5)).await?;
        let status = h
            .state
            .lock()
            .map_err(|_| "job state poisoned".to_owned())?
            .status;
        Ok(json!({ "ok": true, "job_id": h.job_id, "status": status, "cancelled": true }))
    }
    pub fn cancel_all(&self) {
        if let Ok(g) = self.jobs.lock() {
            for h in g.values() {
                h.cancel.cancel();
            }
        }
    }
}

async fn pump_stream(
    mut reader: impl AsyncRead + Unpin,
    state: Arc<Mutex<JobBuffers>>,
    is_stdout: bool,
    log_file: Arc<Mutex<fs::File>>,
    redactor: Arc<Redactor>,
) {
    let (label, mut buf) = (if is_stdout { "out" } else { "err" }, [0u8; 4096]);
    while let Ok(n) = reader.read(&mut buf).await
        && n > 0
    {
        let chunk = &buf[..n];
        if let Ok(mut g) = state.lock() {
            if is_stdout {
                g.stdout.push(chunk);
            } else {
                g.stderr.push(chunk);
            }
        }
        let redacted = redactor.redact(TextKind::Output, &String::from_utf8_lossy(chunk));
        if let Ok(mut lf) = log_file.lock() {
            let _ = write!(lf, "[{label}] {redacted}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::AllowlistExecutor;
    use tempfile::tempdir;
    #[tokio::test]
    async fn start_wait_and_cancel_real_async_job() {
        let dir = tempdir().unwrap();
        let (ws, allowlist) = (dir.path().join("ws"), dir.path().join("allowlist.toml"));
        fs::create_dir(&ws).unwrap();
        let prog = if cfg!(windows) {
            "python.exe"
        } else {
            "python3"
        };
        fs::write(
            ws.join("ok.py"),
            "import time\nprint('ASYNC_OK')\ntime.sleep(0.1)\n",
        )
        .unwrap();
        fs::write(ws.join("sleep_job.py"), "import time\ntime.sleep(30)\n").unwrap();
        fs::write(&allowlist, format!("max_timeout_ms = 18000\nmax_response_bytes = 98304\nallow_shell_exec = false\nenable_async_jobs = true\n[presets.py_echo]\nprogram = \"{prog}\"\nfixed_args = []\nallow_extra_args = true\n")).unwrap();
        let (executor, mgr) = (
            AllowlistExecutor::load(&ws, &allowlist).unwrap(),
            AsyncJobManager::new(),
        );
        let started = mgr
            .start_job(&executor, &ws, "py_echo", &["ok.py".into()], None, Some(30))
            .unwrap();
        assert_eq!(started["status"], "running");
        let job_id = started["job_id"].as_str().unwrap().to_owned();
        let waited = mgr.wait_job(&job_id, Some(10)).await.unwrap();
        assert_eq!(waited["status"], "completed");
        assert!(waited["stdout"].as_str().unwrap().contains("ASYNC_OK"));
        assert_eq!(
            mgr.wait_job(&job_id, Some(1)).await.unwrap()["stdout"],
            waited["stdout"]
        );
        let long_id = mgr
            .start_job(
                &executor,
                &ws,
                "py_echo",
                &["sleep_job.py".into()],
                None,
                Some(30),
            )
            .unwrap()["job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let cancelled = mgr.cancel_job(&long_id).await.unwrap();
        assert_eq!(
            (
                cancelled["status"].as_str(),
                cancelled["cancelled"].as_bool()
            ),
            (Some("cancelled"), Some(true))
        );
    }
}
