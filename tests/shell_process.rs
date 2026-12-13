use gemlatch::process;
#[cfg(windows)]
use gemlatch::shell;

use std::io::Write;
use std::time::Duration;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

fn fixture_command(mode: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "fixture_process",
        "--nocapture",
        "--test-threads=1",
    ]);
    command.env("GEMLATCH_SHELL_PROCESS_FIXTURE", mode);
    command
}

// Only subprocesses with the explicit fixture environment variable sleep.
#[test]
#[allow(
    clippy::zombie_processes,
    reason = "Fixture intentionally leaves a descendant for the supervising Job/process-group cleanup test"
)]
fn fixture_process() {
    let mode = std::env::var("GEMLATCH_SHELL_PROCESS_FIXTURE").unwrap_or_default();
    if mode == "tree" || mode == "tree_exit" {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args([
            "--exact",
            "fixture_process",
            "--nocapture",
            "--test-threads=1",
        ]);
        child.env("GEMLATCH_SHELL_PROCESS_FIXTURE", "sleep");
        child.env_remove("GEMLATCH_SHELL_PROCESS_PID_FILE");
        let child = child.spawn().unwrap();
        std::fs::write(
            std::env::var_os("GEMLATCH_SHELL_PROCESS_PID_FILE").unwrap(),
            child.id().to_string(),
        )
        .unwrap();
        if mode == "tree_exit" {
            // Dropping std::process::Child does not terminate the descendant.
            // It inherits stdout/stderr, so the runner must still enforce its
            // deadline after this immediate parent has exited successfully.
            return;
        }
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    if mode != "sleep" {
        return;
    }
    if let Some(path) = std::env::var_os("GEMLATCH_SHELL_PROCESS_PID_FILE") {
        std::fs::write(path, std::process::id().to_string()).unwrap();
    }
    println!("ready 中文");
    eprintln!("stderr ready");
    std::io::stdout().flush().unwrap();
    std::io::stderr().flush().unwrap();
    std::thread::sleep(Duration::from_secs(30));
}

#[tokio::test]
async fn timeout_kills_process_and_preserves_output() {
    let result = process::run(
        fixture_command("sleep"),
        1000,
        65536,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(result.timed_out && !result.cancelled);
    assert!(result.duration_ms < 4000);
    assert!(result.stdout.contains("ready 中文"), "{:?}", result.stdout);
    assert!(result.stderr.contains("stderr ready"));
    assert!(!result.truncated);
}

#[tokio::test]
async fn dropping_future_via_task_abort_kills_descendant_tree() {
    let temp = tempfile::tempdir().unwrap();
    let pid_file = temp.path().join("child.pid");
    let mut command = fixture_command("tree");
    command.env("GEMLATCH_SHELL_PROCESS_PID_FILE", &pid_file);
    let task = tokio::spawn(process::run(
        command,
        30_000,
        1024,
        CancellationToken::new(),
    ));
    let published = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = tokio::fs::read_to_string(&pid_file).await
                && let Ok(pid) = text.parse::<u32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // Always abort, including a failed fixture startup, to avoid leaving a
    // background task alive when an assertion fails.
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let pid = published.expect("fixture did not publish its PID within 5 seconds");
    assert_process_exited(pid).await;
}

#[tokio::test]
async fn timeout_covers_inherited_pipes_after_immediate_parent_exits() {
    let temp = tempfile::tempdir().unwrap();
    let pid_file = temp.path().join("descendant.pid");
    let mut command = fixture_command("tree_exit");
    command.env("GEMLATCH_SHELL_PROCESS_PID_FILE", &pid_file);
    let result = process::run(command, 1000, 65536, CancellationToken::new())
        .await
        .unwrap();
    assert!(result.timed_out && !result.cancelled, "{result:?}");
    assert_eq!(
        result.exit_code,
        Some(0),
        "parent should have already exited"
    );
    assert!(result.duration_ms >= 900 && result.duration_ms < 4000);
    let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
    assert_process_exited(pid).await;
}

#[cfg(windows)]
async fn assert_process_exited(pid: u32) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(ERROR_INVALID_PARAMETER as i32)
        );
        return;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    assert_eq!(
        unsafe { WaitForSingleObject(handle.as_raw_handle(), 2000) },
        WAIT_OBJECT_0,
        "aborted future left process {pid} alive"
    );
}

#[cfg(unix)]
async fn assert_process_exited(pid: u32) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            // An orphaned descendant can remain a zombie until the host's init
            // reaps it; that is already terminated, not a surviving process.
            if let Ok(stat) = tokio::fs::read_to_string(format!("/proc/{pid}/stat")).await
                && stat
                    .rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.starts_with(" Z"))
            {
                break;
            }
            if unsafe { libc::kill(pid as i32, 0) } == -1 {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("aborted future left child alive");
}

#[tokio::test]
async fn active_cancellation_is_reported_separately_from_timeout() {
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let execution = process::run(fixture_command("sleep"), 5000, 65536, cancel);
    let cancelling = async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        trigger.cancel();
    };
    let (result, ()) = tokio::join!(execution, cancelling);
    let result = result.unwrap();
    assert!(result.cancelled && !result.timed_out);
    assert!(result.duration_ms < 2500);
}

#[cfg(windows)]
#[tokio::test]
async fn powershell_and_cmd_execute_chinese_with_native_exit_codes() {
    let root = tempfile::tempdir().unwrap();
    for (shell, script, code) in [
        (
            shell::Shell::PowerShell,
            "[Console]::Write('中文🙂'); [Console]::Error.Write('错误'); exit 7",
            7,
        ),
        (
            shell::Shell::Cmd,
            "echo 中文 & echo 错误 1>&2 & exit /b 9",
            9,
        ),
    ] {
        let result = shell::execute(
            root.path(),
            script,
            None,
            shell,
            Some(5000),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(!result.timed_out && !result.cancelled, "{result:?}");
        assert_eq!(result.exit_code, Some(code));
        assert!(result.stdout.contains("中文"), "{result:?}");
        assert!(result.stderr.contains("错误"), "{result:?}");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn cmd_preserves_embedded_quotes_and_uses_validated_cwd() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("目录")).unwrap();
    let result = shell::execute(
        root.path(),
        "echo \"hello world\" > \"中文 文件.txt\" & type \"中文 文件.txt\"",
        Some("目录"),
        shell::Shell::Cmd,
        Some(5000),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.exit_code, Some(0), "{result:?}");
    assert!(result.stdout.contains("\"hello world\""), "{result:?}");
    assert!(root.path().join("目录/中文 文件.txt").is_file());
}
