pub use crate::fs_util::canonical_ws_key;
use crate::fs_util::{now_iso, process_alive, write_atomic};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime},
};

const POOL_FILE_NAME: &str = "conv_pool.json";
pub const DEFAULT_MAX_REUSES: u32 = 10;
pub const DEFAULT_MAX_AGE_MIN: u64 = 180;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotStatus {
    Idle,
    Busy,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolSlot {
    pub conv_id: String,
    pub target_id: String,
    pub chat_url: String,
    pub workspace_root: String,
    #[serde(default)]
    pub mentioned_app: Option<String>,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub web_model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    pub status: SlotStatus,
    #[serde(default)]
    pub busy_pid: Option<u32>,
    #[serde(default)]
    pub reuse_count: u32,
    #[serde(default)]
    pub created_at: String,
    pub updated_at: String,
}
impl PoolSlot {
    pub fn is_expired(&self, max_reuses: u32, max_age_min: u64, now: jiff::Timestamp) -> bool {
        if self.reuse_count >= max_reuses {
            return true;
        }
        let ts = if self.created_at.is_empty() {
            &self.updated_at
        } else {
            &self.created_at
        };
        ts.parse::<jiff::Timestamp>()
            .ok()
            .and_then(|c| Duration::try_from(now.duration_since(c)).ok())
            .is_some_and(|age| age >= Duration::from_secs(max_age_min.saturating_mul(60)))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ConvPoolState {
    #[serde(default)]
    pub slots: Vec<PoolSlot>,
}

pub fn extract_conv_id(url: &str) -> String {
    let segs: Vec<_> = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match segs.as_slice() {
        ["app", id] | ["u", _, "app", id] if !id.is_empty() => (*id).to_owned(),
        _ => String::new(),
    }
}
pub fn default_pool_dir() -> PathBuf {
    if let Ok(d) = std::env::var("GEMLATCH_POOL_DIR")
        && !d.trim().is_empty()
    {
        return PathBuf::from(d.trim());
    }
    std::env::temp_dir().join("gemlatch-conv-pool")
}

struct CachedPool {
    state: ConvPoolState,
    mtime: Option<SystemTime>,
}
fn pool_cache() -> &'static Mutex<HashMap<PathBuf, CachedPool>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedPool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub struct ConvPool {
    dir: PathBuf,
}
impl ConvPool {
    pub fn open_default() -> Self {
        Self {
            dir: default_pool_dir(),
        }
    }
    pub fn open_in(dir: PathBuf) -> Self {
        Self { dir }
    }
    fn with_state<T>(
        &self,
        persist: bool,
        f: impl FnOnce(&mut ConvPoolState) -> (bool, T),
    ) -> std::io::Result<T> {
        let path = self.dir.join(POOL_FILE_NAME);
        let disk_mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let mut cache = pool_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = cache.entry(path.clone()).or_insert_with(|| CachedPool {
            state: read_pool(&path),
            mtime: disk_mtime,
        });
        if disk_mtime != entry.mtime {
            entry.state = read_pool(&path);
            entry.mtime = disk_mtime;
        }
        let (dirty, out) = f(&mut entry.state);
        if dirty && persist {
            fs::create_dir_all(&self.dir)?;
            write_atomic(
                &path,
                &serde_json::to_vec(&entry.state).map_err(std::io::Error::other)?,
            )?;
            entry.mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        }
        Ok(out)
    }
    pub fn reap_dead_leases(&self) -> std::io::Result<ConvPoolState> {
        Ok(self.reap_and_collect_expired()?.0)
    }
    pub fn reap_and_collect_expired(&self) -> std::io::Result<(ConvPoolState, Vec<String>)> {
        self.with_state(true, |s| {
            let (c, e) = reap_collect(
                s,
                DEFAULT_MAX_REUSES,
                DEFAULT_MAX_AGE_MIN,
                jiff::Timestamp::now(),
            );
            (c, (s.clone(), e))
        })
    }
    pub fn snapshot_and_reap(&self) -> std::io::Result<ConvPoolState> {
        self.reap_dead_leases()
    }
    pub fn lease_idle_slot(
        &self,
        ws: &Path,
        mention: Option<&str>,
        ui_mode: Option<&str>,
        excluded: &[String],
    ) -> std::io::Result<Option<PoolSlot>> {
        self.lease_idle_slot_with_limits(
            ws,
            mention,
            ui_mode,
            excluded,
            DEFAULT_MAX_REUSES,
            DEFAULT_MAX_AGE_MIN,
        )
    }
    pub fn lease_idle_slot_with_limits(
        &self,
        ws: &Path,
        mention: Option<&str>,
        ui_mode: Option<&str>,
        excluded: &[String],
        max_r: u32,
        max_age: u64,
    ) -> std::io::Result<Option<PoolSlot>> {
        let ws_key = canonical_ws_key(ws);
        self.with_state(true, |state| {
            let reaped = reap_collect(state, max_r, max_age, jiff::Timestamp::now()).0;
            let chosen = state
                .slots
                .iter_mut()
                .find(|s| {
                    s.status == SlotStatus::Idle
                        && s.workspace_root == ws_key
                        && mention_matches(s.mentioned_app.as_deref(), mention)
                        && match (s.ui_mode.as_deref(), ui_mode) {
                            (_, None) | (None, Some(_)) => true,
                            (Some(a), Some(b)) => crate::gemini_dom::ui_mode_matches(Some(a), b),
                        }
                        && !excluded.iter().any(|u| u == &s.chat_url)
                })
                .map(|s| {
                    s.reuse_count = s.reuse_count.saturating_add(1);
                    (s.status, s.busy_pid, s.updated_at) =
                        (SlotStatus::Busy, Some(std::process::id()), now_iso());
                    s.clone()
                });
            (reaped || chosen.is_some(), chosen)
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub fn mark_busy(
        &self,
        tid: &str,
        url: &str,
        ws: Option<&Path>,
        mention: Option<&str>,
        ui: Option<&str>,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> std::io::Result<()> {
        let _ = self.claim_inner(tid, url, ws, mention, ui, model, thinking, true)?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub fn try_claim_tab(
        &self,
        tid: &str,
        url: &str,
        ws: Option<&Path>,
        mention: Option<&str>,
        ui: Option<&str>,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> std::io::Result<bool> {
        self.claim_inner(tid, url, ws, mention, ui, model, thinking, false)
    }
    #[allow(clippy::too_many_arguments)]
    fn claim_inner(
        &self,
        tid: &str,
        url: &str,
        ws: Option<&Path>,
        mention: Option<&str>,
        ui: Option<&str>,
        model: Option<&str>,
        thinking: Option<&str>,
        steal: bool,
    ) -> std::io::Result<bool> {
        let ext = extract_conv_id(url);
        let conv_id = if ext.is_empty() {
            format!("tab:{tid}")
        } else {
            ext
        };
        let (ws_key, pid) = (
            ws.map(canonical_ws_key).unwrap_or_default(),
            std::process::id(),
        );
        self.with_state(true, |state| {
            let reaped = reap_collect(
                state,
                DEFAULT_MAX_REUSES,
                DEFAULT_MAX_AGE_MIN,
                jiff::Timestamp::now(),
            )
            .0;
            let now = now_iso();
            if let Some(s) = state.slots.iter_mut().find(|s| slot_matches(s, tid, url)) {
                if !steal && s.status == SlotStatus::Busy && s.busy_pid.is_some_and(|o| o != pid) {
                    return (reaped, false);
                }
                (s.conv_id, s.target_id) = (conv_id, tid.to_owned());
                if !url.is_empty() {
                    s.chat_url = url.to_owned();
                }
                if !ws_key.is_empty() {
                    s.workspace_root = ws_key;
                }
                if mention.is_some() {
                    s.mentioned_app = mention.map(str::to_owned);
                }
                if ui.is_some() {
                    s.ui_mode = ui.map(str::to_owned);
                }
                if model.is_some() {
                    s.web_model = model.map(str::to_owned);
                }
                if thinking.is_some() {
                    s.thinking = thinking.map(str::to_owned);
                }
                if s.created_at.is_empty() {
                    s.created_at = now.clone();
                }
                (s.status, s.busy_pid, s.updated_at) = (SlotStatus::Busy, Some(pid), now);
            } else {
                state.slots.push(PoolSlot {
                    conv_id,
                    target_id: tid.to_owned(),
                    chat_url: url.to_owned(),
                    workspace_root: ws_key,
                    mentioned_app: mention.map(str::to_owned),
                    ui_mode: ui.map(str::to_owned),
                    web_model: model.map(str::to_owned),
                    thinking: thinking.map(str::to_owned),
                    status: SlotStatus::Busy,
                    busy_pid: Some(pid),
                    reuse_count: 0,
                    created_at: now.clone(),
                    updated_at: now,
                });
            }
            (true, true)
        })
    }
    pub fn release_slot(
        &self,
        tid: &str,
        url: &str,
        keep: bool,
        ui: Option<&str>,
    ) -> std::io::Result<()> {
        let pid = std::process::id();
        self.with_state(true, |state| {
            if keep {
                let now_ts = jiff::Timestamp::now();
                for s in state
                    .slots
                    .iter_mut()
                    .filter(|s| slot_matches(s, tid, url) && s.busy_pid.is_none_or(|o| o == pid))
                {
                    if !url.is_empty() {
                        s.chat_url = url.to_owned();
                        let c = extract_conv_id(url);
                        if !c.is_empty() {
                            s.conv_id = c;
                        }
                    }
                    if ui.is_some() {
                        s.ui_mode = ui.map(str::to_owned);
                    }
                    (s.status, s.busy_pid, s.updated_at) = (SlotStatus::Idle, None, now_iso());
                }
                state.slots.retain(|s| {
                    !(slot_matches(s, tid, url)
                        && s.status == SlotStatus::Idle
                        && s.is_expired(DEFAULT_MAX_REUSES, DEFAULT_MAX_AGE_MIN, now_ts))
                });
            } else {
                state.slots.retain(|s| !slot_matches(s, tid, url));
            }
            (true, ())
        })
    }
}

fn read_pool(p: &Path) -> ConvPoolState {
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn slot_matches(s: &PoolSlot, tid: &str, url: &str) -> bool {
    s.target_id == tid || (!extract_conv_id(url).is_empty() && s.chat_url == url)
}
fn mention_matches(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x
            .trim()
            .trim_start_matches('@')
            .eq_ignore_ascii_case(y.trim().trim_start_matches('@')),
        (None, None) => true,
        _ => false,
    }
}
fn reap_collect(
    state: &mut ConvPoolState,
    max_r: u32,
    max_age: u64,
    now: jiff::Timestamp,
) -> (bool, Vec<String>) {
    let mut changed = false;
    for s in &mut state.slots {
        if s.status == SlotStatus::Busy && s.busy_pid.is_none_or(|p| !process_alive(p)) {
            (s.status, s.busy_pid, s.updated_at, changed) =
                (SlotStatus::Idle, None, now_iso(), true);
        }
    }
    let mut expired = Vec::new();
    state.slots.retain(|s| {
        if s.status == SlotStatus::Idle && s.is_expired(max_r, max_age, now) {
            expired.push(s.target_id.clone());
            false
        } else {
            true
        }
    });
    (changed || !expired.is_empty(), expired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    fn save_state(pool: &ConvPool, state: ConvPoolState) {
        pool.with_state(true, |s| {
            *s = state;
            (true, ())
        })
        .unwrap();
    }
    #[test]
    fn pid_bound_lease_reaps_dead_owner_and_isolates_workspace() {
        let dir = tempdir().unwrap();
        let pool = ConvPool::open_in(dir.path().join("pool"));
        let (ws1, ws2) = (dir.path().join("work_a"), dir.path().join("work_b"));
        fs::create_dir_all(&ws1).unwrap();
        fs::create_dir_all(&ws2).unwrap();
        save_state(
            &pool,
            ConvPoolState {
                slots: vec![PoolSlot {
                    conv_id: "c_dead".into(),
                    target_id: "t1".into(),
                    chat_url: "https://gemini.google.com/app/c_dead".into(),
                    workspace_root: canonical_ws_key(&ws1),
                    mentioned_app: Some("agy".into()),
                    ui_mode: Some("task".into()),
                    web_model: Some("Neon".into()),
                    thinking: Some("high".into()),
                    status: SlotStatus::Busy,
                    busy_pid: Some(999_999),
                    reuse_count: 0,
                    created_at: now_iso(),
                    updated_at: now_iso(),
                }],
            },
        );
        assert!(
            pool.lease_idle_slot(&ws2, Some("agy"), None, &[])
                .unwrap()
                .is_none()
        );
        let leased = pool
            .lease_idle_slot(&ws1, Some("agy"), None, &[])
            .unwrap()
            .unwrap();
        assert_eq!(
            (leased.conv_id.as_str(), leased.busy_pid),
            ("c_dead", Some(std::process::id()))
        );
        assert!(
            pool.lease_idle_slot(&ws1, Some("agy"), None, &[])
                .unwrap()
                .is_none()
        );
        pool.release_slot("t1", "https://gemini.google.com/app/c_dead", true, None)
            .unwrap();
        assert_eq!(
            pool.lease_idle_slot(&ws1, Some("agy"), None, &[])
                .unwrap()
                .unwrap()
                .conv_id,
            "c_dead"
        );
        pool.release_slot(
            "t1",
            "https://gemini.google.com/app/c_dead",
            true,
            Some("task"),
        )
        .unwrap();
        assert!(
            pool.lease_idle_slot(&ws1, Some("agy"), Some("chat"), &[])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            pool.lease_idle_slot(&ws1, Some("agy"), Some("task"), &[])
                .unwrap()
                .unwrap()
                .ui_mode
                .as_deref(),
            Some("task")
        );
    }
    #[test]
    fn try_claim_tab_respects_live_owner_and_claims_idle() {
        let dir = tempdir().unwrap();
        let (pool, ws1) = (
            ConvPool::open_in(dir.path().join("pool")),
            dir.path().join("work_a"),
        );
        fs::create_dir_all(&ws1).unwrap();
        assert!(
            pool.try_claim_tab(
                "tab_x",
                "https://gemini.google.com/app/c1",
                Some(&ws1),
                Some("agy"),
                None,
                Some("Neon"),
                Some("high")
            )
            .unwrap()
        );
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args(if cfg!(windows) {
                &["/c", "ping -n 3 127.0.0.1 >nul"][..]
            } else {
                &["-c", "sleep 2"][..]
            })
            .spawn()
            .unwrap();
        let pid = child.id();
        pool.with_state(true, |st| {
            st.slots[0].busy_pid = Some(pid);
            (true, ())
        })
        .unwrap();
        assert!(
            !pool
                .try_claim_tab(
                    "tab_x",
                    "https://gemini.google.com/app/c1",
                    Some(&ws1),
                    Some("agy"),
                    None,
                    Some("Neon"),
                    Some("high")
                )
                .unwrap()
        );
        assert!(
            pool.try_claim_tab(
                "tab_fresh_1",
                "https://gemini.google.com/app",
                Some(&ws1),
                Some("agy"),
                None,
                Some("Neon"),
                Some("high")
            )
            .unwrap()
        );
        let _ = (child.kill(), child.wait());
    }
    #[test]
    fn slot_lifetime_evicts_on_max_reuses_and_max_age() {
        let dir = tempdir().unwrap();
        let (pool, ws) = (
            ConvPool::open_in(dir.path().join("pool")),
            dir.path().join("ws"),
        );
        fs::create_dir_all(&ws).unwrap();
        let url = "https://gemini.google.com/app/c_life";
        assert!(
            pool.try_claim_tab(
                "t_life",
                url,
                Some(&ws),
                Some("agy"),
                None,
                Some("Neon"),
                Some("high")
            )
            .unwrap()
        );
        pool.release_slot("t_life", url, true, None).unwrap();
        for exp in 1..=DEFAULT_MAX_REUSES {
            assert_eq!(
                pool.lease_idle_slot(&ws, Some("agy"), None, &[])
                    .unwrap()
                    .unwrap()
                    .reuse_count,
                exp
            );
            pool.release_slot("t_life", url, true, None).unwrap();
        }
        assert!(
            pool.lease_idle_slot(&ws, Some("agy"), None, &[])
                .unwrap()
                .is_none()
                && pool.snapshot_and_reap().unwrap().slots.is_empty()
        );
        let old_ts = jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_secs(
                (DEFAULT_MAX_AGE_MIN as i64 + 1) * 60,
            ))
            .unwrap();
        let mut old_iso = String::new();
        jiff::fmt::temporal::DateTimePrinter::new()
            .precision(Some(3))
            .print_timestamp(&old_ts, &mut old_iso)
            .unwrap();
        save_state(
            &pool,
            ConvPoolState {
                slots: vec![PoolSlot {
                    conv_id: "c_old".into(),
                    target_id: "t_old".into(),
                    chat_url: "https://gemini.google.com/app/c_old".into(),
                    workspace_root: canonical_ws_key(&ws),
                    mentioned_app: Some("agy".into()),
                    ui_mode: Some("task".into()),
                    web_model: Some("Neon".into()),
                    thinking: Some("high".into()),
                    status: SlotStatus::Idle,
                    busy_pid: None,
                    reuse_count: 1,
                    created_at: old_iso,
                    updated_at: now_iso(),
                }],
            },
        );
        assert!(
            pool.lease_idle_slot(&ws, Some("agy"), None, &[])
                .unwrap()
                .is_none()
                && pool.snapshot_and_reap().unwrap().slots.is_empty()
        );
    }
}
