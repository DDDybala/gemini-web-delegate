use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::OnceLock,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const HEAD_BYTES: usize = 8 * 1024;
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);
pub const WIN_CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainStatus {
    pub cargo: bool,
    pub git: bool,
    pub python: bool,
}

fn contains_dir(list: &[PathBuf], dir: &Path) -> bool {
    list.iter().any(|e| {
        if cfg!(windows) {
            e.to_string_lossy()
                .eq_ignore_ascii_case(&dir.to_string_lossy())
        } else {
            e == dir
        }
    })
}
fn push_unique_dir(out: &mut Vec<PathBuf>, dir: PathBuf) {
    if dir.is_dir() && !contains_dir(out, &dir) {
        out.push(dir);
    }
}

pub fn discover_toolchain_dirs() -> Vec<PathBuf> {
    let (mut dirs, env_path) = (Vec::new(), |k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    if let Some(ch) = env_path("CARGO_HOME") {
        push_unique_dir(&mut dirs, ch.join("bin"));
    }
    #[cfg(windows)]
    {
        if let Some(p) = env_path("USERPROFILE") {
            push_unique_dir(&mut dirs, p.join(".cargo/bin"));
        }
        for d in ['C', 'D', 'E'] {
            push_unique_dir(&mut dirs, PathBuf::from(format!("{d}:\\Rust\\.cargo\\bin")));
        }
        if let Some(la) = env_path("LOCALAPPDATA") {
            if let Ok(entries) = std::fs::read_dir(la.join("Programs/Python")) {
                let mut pys: Vec<PathBuf> = entries
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                pys.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
                for py in pys {
                    let s = py.join("Scripts");
                    push_unique_dir(&mut dirs, py);
                    push_unique_dir(&mut dirs, s);
                }
            }
            push_unique_dir(&mut dirs, la.join("Programs/Git/cmd"));
        }
        if let Some(ad) = env_path("APPDATA") {
            push_unique_dir(&mut dirs, ad.join("npm"));
        }
        if let Some(pf) = env_path("ProgramFiles") {
            push_unique_dir(&mut dirs, pf.join("Git/cmd"));
            push_unique_dir(&mut dirs, pf.join("Git/bin"));
        }
        if let Some(pf86) = env_path("ProgramFiles(x86)") {
            push_unique_dir(&mut dirs, pf86.join("Git/cmd"));
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(h) = env_path("HOME") {
            push_unique_dir(&mut dirs, h.join(".cargo/bin"));
        }
        for s in ["/usr/local/bin", "/opt/homebrew/bin"] {
            push_unique_dir(&mut dirs, PathBuf::from(s));
        }
    }
    dirs
}
pub fn build_augmented_path(current_path: Option<&OsStr>, extra_dirs: &[PathBuf]) -> OsString {
    let mut entries: Vec<PathBuf> = current_path
        .map(|r| {
            std::env::split_paths(r)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    for dir in extra_dirs {
        if !dir.as_os_str().is_empty() && !contains_dir(&entries, dir) {
            entries.push(dir.clone());
        }
    }
    std::env::join_paths(&entries)
        .unwrap_or_else(|_| current_path.map(OsStr::to_os_string).unwrap_or_default())
}
fn cached_toolchain_dirs() -> &'static [PathBuf] {
    static DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    DIRS.get_or_init(discover_toolchain_dirs)
}
pub fn augmented_path() -> OsString {
    build_augmented_path(std::env::var_os("PATH").as_deref(), cached_toolchain_dirs())
}
pub fn augment_current_process_path() {
    let p = augmented_path();
    unsafe {
        std::env::set_var("PATH", p);
    }
}
pub fn augment_toolchain_env(cmd: &mut Command) -> &mut Command {
    cmd.env("PATH", augmented_path())
}
pub fn augment_toolchain_env_std(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd.env("PATH", augmented_path())
}

fn find_executable_file(candidate: &Path) -> Option<PathBuf> {
    if candidate.is_file() {
        return Some(candidate.to_path_buf());
    }
    #[cfg(windows)]
    if candidate.extension().is_none() {
        for ext in [".exe", ".cmd", ".bat", ".com"] {
            let mut raw = candidate.as_os_str().to_os_string();
            raw.push(ext);
            let p = PathBuf::from(raw);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}
pub fn resolve_program_in_dirs(program: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let t = program.trim();
    if t.is_empty() {
        return None;
    }
    if t.contains(['/', '\\']) {
        find_executable_file(Path::new(t))
    } else {
        dirs.iter().find_map(|d| find_executable_file(&d.join(t)))
    }
}
pub fn resolve_toolchain_program(program: &str) -> String {
    let dirs: Vec<PathBuf> = std::env::split_paths(&augmented_path()).collect();
    resolve_program_in_dirs(program, &dirs)
        .map_or_else(|| program.to_owned(), |p| p.to_string_lossy().into_owned())
}
pub fn probe_toolchains() -> ToolchainStatus {
    let dirs: Vec<PathBuf> = std::env::split_paths(&augmented_path()).collect();
    ToolchainStatus {
        cargo: resolve_program_in_dirs("cargo", &dirs).is_some(),
        git: resolve_program_in_dirs("git", &dirs).is_some(),
        python: resolve_program_in_dirs("python", &dirs).is_some()
            || resolve_program_in_dirs("python3", &dirs).is_some(),
    }
}
pub fn apply_hidden_windows_flags(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(WIN_CREATE_NO_WINDOW);
    }
    cmd
}
pub fn apply_hidden_windows_flags_tokio(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(WIN_CREATE_NO_WINDOW);
    cmd
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureMode {
    #[default]
    HeadTail,
    Prefix,
}
#[derive(Debug, Serialize)]
pub struct ProcessResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_omitted_bytes: u64,
    pub stderr_omitted_bytes: u64,
}

pub async fn run(
    command: Command,
    timeout_ms: u64,
    max_bytes: usize,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    run_with_capture(
        command,
        timeout_ms,
        max_bytes,
        CaptureMode::HeadTail,
        cancel,
    )
    .await
}
pub async fn run_with_capture(
    mut command: Command,
    timeout_ms: u64,
    max_bytes: usize,
    capture_mode: CaptureMode,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    if timeout_ms == 0 || max_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "timeout_ms and max_bytes must be positive",
        ));
    }
    let started = Instant::now();
    let deadline = started
        .checked_add(Duration::from_millis(timeout_ms))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "timeout_ms is too large"))?;
    let (mut stdout, mut stderr) = (
        Capture::new(max_bytes, capture_mode),
        Capture::new(max_bytes, capture_mode),
    );
    if cancel.is_cancelled() {
        return Ok(make_result(None, stdout, stderr, started, false, true));
    }
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, mut tree) = platform::spawn(&mut command)?;
    let (mut out_p, mut err_p, mut status) = (
        child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing stdout pipe"))?,
        child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing stderr pipe"))?,
        None,
    );
    enum Done {
        Finished(io::Result<()>),
        Timeout,
        Cancelled,
    }
    let done = {
        let exec = async {
            tokio::try_join!(
                wait(&mut child, &mut status),
                drain(&mut out_p, &mut stdout),
                drain(&mut err_p, &mut stderr)
            )?;
            Ok(())
        };
        tokio::pin!(exec);
        tokio::select! { biased; _ = cancel.cancelled() => Done::Cancelled, _ = tokio::time::sleep_until(deadline) => Done::Timeout, r = &mut exec => Done::Finished(r) }
    };
    let _ = tree.terminate();
    let (timed_out, cancelled) = match done {
        Done::Finished(r) => {
            r?;
            (false, false)
        }
        reason => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, async {
                tokio::try_join!(
                    wait(&mut child, &mut status),
                    drain(&mut out_p, &mut stdout),
                    drain(&mut err_p, &mut stderr)
                )
            })
            .await;
            (
                matches!(reason, Done::Timeout),
                matches!(reason, Done::Cancelled),
            )
        }
    };
    Ok(make_result(
        status, stdout, stderr, started, timed_out, cancelled,
    ))
}
async fn wait(child: &mut Child, status: &mut Option<ExitStatus>) -> io::Result<()> {
    *status = Some(child.wait().await?);
    Ok(())
}
async fn drain(reader: &mut (impl AsyncRead + Unpin), capture: &mut Capture) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        capture.push(&buf[..n]);
    }
}
fn make_result(
    status: Option<ExitStatus>,
    stdout: Capture,
    stderr: Capture,
    started: Instant,
    timed_out: bool,
    cancelled: bool,
) -> ProcessResult {
    let (stdout_total_bytes, stderr_total_bytes) = (stdout.total, stderr.total);
    let ((stdout, stdout_omitted_bytes), (stderr, stderr_omitted_bytes)) =
        (stdout.finish(), stderr.finish());
    ProcessResult {
        exit_code: status.and_then(|s| s.code()),
        stdout,
        stderr,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        timed_out,
        cancelled,
        truncated: stdout_omitted_bytes != 0 || stderr_omitted_bytes != 0,
        stdout_truncated: stdout_omitted_bytes != 0,
        stderr_truncated: stderr_omitted_bytes != 0,
        stdout_total_bytes,
        stderr_total_bytes,
        stdout_omitted_bytes,
        stderr_omitted_bytes,
    }
}

pub(crate) struct Capture {
    mode: CaptureMode,
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}
impl Capture {
    pub(crate) fn new(max_bytes: usize, mode: CaptureMode) -> Self {
        let h = match mode {
            CaptureMode::HeadTail => HEAD_BYTES.min(max_bytes),
            CaptureMode::Prefix => max_bytes,
        };
        Self {
            mode,
            head_limit: h,
            tail_limit: max_bytes - h,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let c = (self.head_limit - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..c]);
        let rest = &bytes[c..];
        if self.tail_limit == 0 {
            return;
        }
        if rest.len() >= self.tail_limit {
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - self.tail_limit..]);
        } else {
            self.tail
                .drain(..(self.tail.len() + rest.len()).saturating_sub(self.tail_limit));
            self.tail.extend(rest);
        }
    }
    pub(crate) fn recent_tail(&self, limit: usize) -> String {
        let mut b: Vec<u8> = self
            .tail
            .iter()
            .skip(self.tail.len().saturating_sub(limit))
            .copied()
            .collect();
        b.drain(..b.iter().take_while(|x| (**x & 0xc0) == 0x80).count());
        String::from_utf8_lossy(&b).into_owned()
    }
    pub(crate) fn finish(mut self) -> (String, u64) {
        if self.total <= (self.head.len() + self.tail.len()) as u64 {
            self.head.extend(self.tail);
            return (decode_bytes(&self.head), 0);
        }
        let (head, tail) = (
            &self.head[..utf8_prefix_end(&self.head)],
            self.tail.make_contiguous(),
        );
        let tail = &tail[tail.iter().take_while(|b| (**b & 0xc0) == 0x80).count()..];
        let omitted = self.total.saturating_sub((head.len() + tail.len()) as u64);
        let mut text = decode_bytes(head);
        if self.mode == CaptureMode::HeadTail {
            text.push_str(&format!("\n[... {omitted} bytes omitted ...]\n"));
            text.push_str(&decode_bytes(tail));
        }
        (text, omitted)
    }
}
fn decode_bytes(bytes: &[u8]) -> String {
    if let Ok(t) = std::str::from_utf8(bytes) {
        return t.to_owned();
    }
    #[cfg(windows)]
    if let Some(d) = decode_windows_codepage(bytes) {
        return d;
    }
    String::from_utf8_lossy(bytes).into_owned()
}
#[cfg(windows)]
fn decode_windows_codepage(bytes: &[u8]) -> Option<String> {
    unsafe extern "system" {
        fn MultiByteToWideChar(
            cp: u32,
            flags: u32,
            src: *const u8,
            src_len: i32,
            dst: *mut u16,
            dst_len: i32,
        ) -> i32;
    }
    let src_len = i32::try_from(bytes.len()).ok()?;
    if src_len == 0 {
        return Some(String::new());
    }
    for cp in [1u32, 0u32] {
        let len =
            unsafe { MultiByteToWideChar(cp, 8, bytes.as_ptr(), src_len, std::ptr::null_mut(), 0) };
        if len <= 0 {
            continue;
        }
        let mut buf = vec![0u16; len as usize];
        let n =
            unsafe { MultiByteToWideChar(cp, 8, bytes.as_ptr(), src_len, buf.as_mut_ptr(), len) };
        if n > 0
            && let Ok(t) = String::from_utf16(&buf[..n as usize])
        {
            return Some(t);
        }
    }
    None
}
fn utf8_prefix_end(bytes: &[u8]) -> usize {
    let Some(mut s) = bytes.len().checked_sub(1) else {
        return 0;
    };
    while s > 0 && (bytes[s] & 0xc0) == 0x80 {
        s -= 1;
    }
    let w = match bytes[s] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if bytes.len() - s < w { s } else { bytes.len() }
}

#[cfg(windows)]
pub(crate) mod platform {
    use super::*;
    use std::{
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
            },
        },
    };
    pub(crate) struct TreeGuard {
        job: Option<OwnedHandle>,
    }
    impl TreeGuard {
        pub(crate) fn terminate(&mut self) -> io::Result<()> {
            drop(self.job.take());
            Ok(())
        }
    }
    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, TreeGuard)> {
        let raw_job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw_job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let guard = TreeGuard { job: Some(job) };
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let child = command.spawn()?;
        let proc = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("missing process handle"))?;
        if unsafe { AssignProcessToJobObject(guard.job.as_ref().unwrap().as_raw_handle(), proc) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        resume_initial_thread(
            child
                .id()
                .ok_or_else(|| io::Error::other("missing process id"))?,
        )?;
        Ok((child, guard))
    }
    fn resume_initial_thread(pid: u32) -> io::Result<()> {
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snap = unsafe { OwnedHandle::from_raw_handle(snap) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = unsafe { Thread32First(snap.as_raw_handle(), &mut entry) };
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let th = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if th.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let th = unsafe { OwnedHandle::from_raw_handle(th) };
                let prev = unsafe { ResumeThread(th.as_raw_handle()) };
                if prev == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return if prev != 1 {
                    Err(io::Error::other("unexpected initial thread suspend count"))
                } else {
                    Ok(())
                };
            }
            found = unsafe { Thread32Next(snap.as_raw_handle(), &mut entry) };
        }
        Err(io::Error::other(
            "could not find suspended process's initial thread",
        ))
    }
}

#[cfg(unix)]
pub(crate) mod platform {
    use super::*;
    pub(crate) struct TreeGuard {
        process_group: Option<libc::pid_t>,
    }
    impl TreeGuard {
        pub(crate) fn terminate(&mut self) -> io::Result<()> {
            if let Some(group) = self.process_group.take()
                && unsafe { libc::kill(-group, libc::SIGKILL) } == -1
            {
                let err = io::Error::last_os_error();
                if !is_ignorable_kill_errno(err.raw_os_error()) {
                    return Err(err);
                }
            }
            Ok(())
        }
    }
    impl Drop for TreeGuard {
        fn drop(&mut self) {
            let _ = self.terminate();
        }
    }
    fn is_ignorable_kill_errno(errno: Option<i32>) -> bool {
        matches!(errno, Some(libc::ESRCH | libc::EPERM))
    }
    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, TreeGuard)> {
        command.process_group(0);
        let child = command.spawn()?;
        let pg = libc::pid_t::try_from(
            child
                .id()
                .ok_or_else(|| io::Error::other("missing process id"))?,
        )
        .map_err(|_| io::Error::other("process id does not fit pid_t"))?;
        Ok((
            child,
            TreeGuard {
                process_group: Some(pg),
            },
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn kill_errno_classification() {
            assert!(
                is_ignorable_kill_errno(Some(libc::ESRCH))
                    && is_ignorable_kill_errno(Some(libc::EPERM))
            );
            assert!(
                !is_ignorable_kill_errno(Some(libc::EINVAL))
                    && !is_ignorable_kill_errno(Some(libc::EIO))
                    && !is_ignorable_kill_errno(None)
            );
        }

        #[tokio::test]
        async fn terminate_clears_process_group() {
            let mut cmd = Command::new("sleep");
            cmd.arg("30").kill_on_drop(true);
            let (mut child, mut tree) = spawn(&mut cmd).unwrap();
            assert!(tree.process_group.is_some());
            tree.terminate().unwrap();
            assert_eq!(tree.process_group, None);
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("process group did not terminate")
                .unwrap();
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) mod platform {
    use super::*;
    pub(crate) struct TreeGuard;
    impl TreeGuard {
        pub(crate) fn terminate(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    pub(crate) fn spawn(_: &mut Command) -> io::Result<(Child, TreeGuard)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process tree supervision is unsupported",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_keeps_chinese_utf8_boundaries_and_exact_omission_count() {
        let input = "中文边界🙂".repeat(10_000);
        let mut capture = Capture::new(64 * 1024, CaptureMode::HeadTail);
        for chunk in input.as_bytes().chunks(997) {
            capture.push(chunk);
            assert!(capture.head.len() + capture.tail.len() <= 64 * 1024);
        }
        assert_eq!(capture.total, input.len() as u64);
        let (text, omitted) = capture.finish();
        let (head, rest) = text.split_once("\n[... ").unwrap();
        let (marker, tail) = rest.split_once(" ...]\n").unwrap();
        assert!(input.starts_with(head) && input.ends_with(tail) && !text.contains('\u{fffd}'));
        assert!(head.len() <= 8192 && tail.len() <= 56 * 1024);
        assert_eq!(omitted, (input.len() - head.len() - tail.len()) as u64);
        assert_eq!(marker, format!("{omitted} bytes omitted"));
    }

    #[test]
    fn prefix_does_not_add_marker_or_split_chinese() {
        let mut capture = Capture::new(8, CaptureMode::Prefix);
        capture.push("中文你好".as_bytes());
        assert_eq!(capture.finish(), ("中文".into(), 6));
    }

    #[test]
    fn untruncated_output_decodes_across_head_tail_and_read_boundaries() {
        let input = format!("{}中文🙂", "a".repeat(8191));
        let mut capture = Capture::new(65536, CaptureMode::HeadTail);
        for byte in input.as_bytes() {
            capture.push(&[*byte]);
        }
        assert_eq!(capture.finish(), (input, 0));
    }

    #[test]
    fn tail_handles_a_single_large_read_and_prefix_stays_bounded() {
        let mut capture = Capture::new(8195, CaptureMode::HeadTail);
        capture.push(&vec![b'a'; 100_000]);
        capture.push(b"xyz");
        assert_eq!(capture.head.len() + capture.tail.len(), 8195);
        let (text, omitted) = capture.finish();
        assert!(text.ends_with("xyz") && omitted == 100_003 - 8195);
        let mut prefix = Capture::new(2, CaptureMode::Prefix);
        prefix.push(b"abcdef");
        assert_eq!(prefix.finish(), ("ab".into(), 4));
    }

    #[tokio::test]
    async fn rejects_zero_limits_before_spawning() {
        for (timeout, bytes) in [(0, 1), (1, 0)] {
            let err = run(
                Command::new("nonexistent-program"),
                timeout,
                bytes,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[tokio::test]
    async fn pre_cancel_does_not_spawn() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let res = run(Command::new("nonexistent-program"), 1000, 1, cancel)
            .await
            .unwrap();
        assert!(
            res.cancelled && !res.timed_out && res.exit_code.is_none() && res.stdout.is_empty()
        );
    }

    #[test]
    fn hidden_windows_flags_constant_and_helper_run_git_version() {
        assert_eq!(WIN_CREATE_NO_WINDOW, 0x0800_0000);
        let mut cmd = std::process::Command::new("git");
        apply_hidden_windows_flags(&mut cmd).arg("--version");
        let out = cmd
            .output()
            .expect("git --version should run with hidden flags");
        assert!(out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stdout)
                .to_ascii_lowercase()
                .contains("git")
        );
    }

    #[test]
    fn augment_path_deduplicates_and_resolves_real_toolchain_program() {
        let dir = tempfile::tempdir().unwrap();
        let bin_a = dir.path().join("bin_a");
        let bin_b = dir.path().join("bin_b");
        std::fs::create_dir_all(&bin_a).unwrap();
        std::fs::create_dir_all(&bin_b).unwrap();
        let exe_name = if cfg!(windows) {
            "fake_tool.exe"
        } else {
            "fake_tool"
        };
        let exe_path = bin_b.join(exe_name);
        std::fs::write(&exe_path, b"binary").unwrap();

        let base = std::env::join_paths([&bin_a]).unwrap();
        let merged = build_augmented_path(
            Some(base.as_os_str()),
            &[bin_a.clone(), bin_b.clone(), bin_b.clone()],
        );
        let split: Vec<PathBuf> = std::env::split_paths(&merged).collect();
        assert_eq!(split.len(), 2);
        assert_eq!(split[0], bin_a);
        assert_eq!(split[1], bin_b);

        let resolved = resolve_program_in_dirs("fake_tool", &split).unwrap();
        assert_eq!(resolved, exe_path);
        assert!(resolve_program_in_dirs("definitely_missing_tool_xyz", &split).is_none());

        let status = probe_toolchains();
        assert!(status.git);
        let serialized = serde_json::to_value(&status).unwrap();
        assert!(serialized.get("cargo").is_some());
        assert!(serialized.get("git").is_some());
        assert!(serialized.get("python").is_some());
    }
}
