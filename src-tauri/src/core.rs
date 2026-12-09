//! 應用核心：唯一的連線狀態來源。
//!
//! 每個通道對應一個受管理的 ssh 程序與一個監督任務；同一通道的操作以 op 鎖排序，
//! 連接／停止可重複呼叫而不會建立重複程序。狀態變更後統一發布 `state` 事件給所有視窗。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::askpass::{self, AskpassServer, Prompt, PromptSink};
use crate::logs::{Level, Logger};
use crate::model::{self, AppConfig, Forward, Store, Tunnel};
use crate::{proc, ssh_bin, tr};

const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(45);
const BACKOFF: [u64; 6] = [2, 5, 10, 20, 30, 60];
/// 連線穩定超過此時間後，下次中斷重新從最短間隔開始重試
const STABLE_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    #[default]
    Disconnected,
    Connecting,
    WaitingAuth,
    Connected,
    Reconnecting,
    Stopping,
    Failed,
}

impl Status {
    pub fn active(self) -> bool {
        !matches!(self, Status::Disconnected | Status::Failed)
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    Auth,
    HostKey,
    Config,
    PortInUse,
    PortReserved,
    Network,
    Cancelled,
    SshMissing,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DestCheck {
    pub ok: bool,
    pub message: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Runtime {
    pub status: Status,
    pub message: Option<String>,
    pub error_kind: Option<ErrorKind>,
    pub since: String,
    pub attempt: u32,
    pub next_retry_at: Option<String>,
    pub connected_at: Option<String>,
    pub dest_check: Option<DestCheck>,
    /// 目前執行中的設定；與儲存的設定不同時代表有尚未套用的變更
    pub applied: Option<Tunnel>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelView {
    pub tunnel: Tunnel,
    pub runtime: Runtime,
    pub pending_changes: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub imported: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictInfo {
    pub id: String,
    pub name: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CmdError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<Vec<ConflictInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<BTreeMap<String, String>>,
}

impl CmdError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into(), conflicts: None, fields: None }
    }
}

impl From<anyhow::Error> for CmdError {
    fn from(e: anyhow::Error) -> Self {
        Self::new("error", format!("{e:#}"))
    }
}

pub type CmdResult<T> = Result<T, CmdError>;

#[derive(Default)]
struct Slot {
    rt: Runtime,
    cancel: Option<CancellationToken>,
    task: Option<JoinHandle<()>>,
    op: Arc<tokio::sync::Mutex<()>>,
}

pub struct Core {
    pub app: AppHandle,
    pub logger: Logger,
    pub data_dir: PathBuf,
    store: Store,
    cfg: Mutex<AppConfig>,
    slots: Mutex<HashMap<String, Slot>>,
    pub askpass: OnceLock<Arc<AskpassServer>>,
    /// 測試連線使用的暫時名稱與 SSH 主機別名
    temp_names: Mutex<HashMap<String, (String, String)>>,
    /// 本次連線嘗試中已自動送出記住的密碼；再次被詢問代表密碼不正確，改問使用者
    auto_answered: Mutex<HashSet<String>>,
    auth_pending: Mutex<HashSet<String>>,
    auth_cancelled: Mutex<HashSet<String>>,
    /// 目的服務檢查所開啟的 ssh 通道狀態；只追蹤檢查自己的那條，不受使用者程式的連線影響
    probes: Mutex<HashMap<String, ChanProbe>>,
    pgids: Mutex<HashMap<String, i32>>,
    wake: Notify,
}

fn now() -> String {
    chrono::Local::now().to_rfc3339()
}

/// 目的服務檢查的 ssh 通道進度
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChanProbe {
    /// 已連到本機入口，等待 ssh 為這條連線建立通道
    Waiting,
    /// ssh 已為檢查連線建立的通道編號
    Assigned(u32),
    Confirmed,
    Failed(String),
}

/// 解析 ssh 的 `channel N: ...` 訊息，回傳通道編號與其後的內容
fn channel_event(line: &str) -> Option<(u32, &str)> {
    let start = line.find("channel ")? + "channel ".len();
    let rest = &line[start..];
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    let n = rest[..digits].parse().ok()?;
    Some((n, rest[digits..].strip_prefix(": ")?))
}

/// 單次 ssh 執行的結果
enum Outcome {
    Cancelled,
    /// 測試模式：已建立並完成目的檢查
    Tested(DestCheck),
    Exited { kind: ErrorKind, message: String, connected_for: Option<Duration> },
}

struct Attempt {
    outcome: Outcome,
    authenticated: bool,
    forwarded: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stage {
    pub status: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestResult {
    pub ssh: Stage,
    pub forward: Stage,
    pub destination: Stage,
}

impl Core {
    pub fn new(app: AppHandle, data_dir: PathBuf, log_dir: PathBuf) -> Arc<Self> {
        let store = Store::new(&data_dir);
        let (cfg, warning) = store.load();
        crate::i18n::set_language(cfg.prefs.language.as_deref());
        let core = Arc::new(Self {
            app,
            logger: Logger::new(log_dir),
            data_dir,
            store,
            cfg: Mutex::new(cfg),
            slots: Mutex::new(HashMap::new()),
            askpass: OnceLock::new(),
            temp_names: Mutex::new(HashMap::new()),
            auto_answered: Mutex::new(HashSet::new()),
            auth_pending: Mutex::new(HashSet::new()),
            auth_cancelled: Mutex::new(HashSet::new()),
            probes: Mutex::new(HashMap::new()),
            pgids: Mutex::new(HashMap::new()),
            wake: Notify::new(),
        });
        core.log(Level::Info, None, tr!("log.started"));
        if let Some(w) = warning {
            core.log(Level::Warn, None, w);
        }
        for pgid in proc::cleanup_stale(&core.pid_file()) {
            core.log(Level::Warn, None, tr!("log.staleCleaned", pgid = pgid));
        }
        core
    }

    pub async fn init(self: &Arc<Self>) {
        match AskpassServer::start(self.clone()).await {
            Ok(s) => {
                let _ = self.askpass.set(s);
            }
            Err(e) => self.log(Level::Error, None, tr!("log.askpassFailed", error = e)),
        }
        self.spawn_sleep_watchdog();
        let ids: Vec<String> =
            self.cfg.lock().unwrap().tunnels.iter().filter(|t| t.connect_on_launch).map(|t| t.id.clone()).collect();
        for id in ids {
            if let Err(e) = self.connect(&id).await {
                self.log(Level::Warn, Some(&id), tr!("log.autoConnectFailed", error = e.message));
            }
        }
    }

    // ───────────── 日誌與事件 ─────────────

    pub fn log(&self, level: Level, tunnel_id: Option<&str>, msg: impl Into<String>) {
        let entry = self.logger.push(level, tunnel_id, msg);
        let _ = self.app.emit("log", &entry);
    }

    pub fn views(&self) -> Vec<TunnelView> {
        let tunnels = self.cfg.lock().unwrap().tunnels.clone();
        let slots = self.slots.lock().unwrap();
        tunnels
            .into_iter()
            .map(|t| {
                let rt = slots.get(&t.id).map(|s| s.rt.clone()).unwrap_or_default();
                let pending_changes = rt.status.active()
                    && rt.applied.as_ref().is_some_and(|a| a.connection_key() != t.connection_key());
                TunnelView { tunnel: t, runtime: rt, pending_changes }
            })
            .collect()
    }

    pub fn emit_state(&self) {
        let views = self.views();
        crate::tray::update(&self.app, &views);
        let _ = self.app.emit("state", &views);
    }

    fn set_rt(&self, id: &str, f: impl FnOnce(&mut Runtime)) {
        {
            let mut slots = self.slots.lock().unwrap();
            let Some(slot) = slots.get_mut(id) else { return };
            let before = slot.rt.status;
            f(&mut slot.rt);
            if slot.rt.status != before {
                slot.rt.since = now();
            }
        }
        self.emit_state();
    }

    fn status(&self, id: &str) -> Status {
        self.slots.lock().unwrap().get(id).map(|s| s.rt.status).unwrap_or_default()
    }

    fn op_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.slots.lock().unwrap().entry(id.to_string()).or_default().op.clone()
    }

    // ───────────── 設定 ─────────────

    pub fn config(&self) -> AppConfig {
        self.cfg.lock().unwrap().clone()
    }

    pub fn tunnel(&self, id: &str) -> CmdResult<Tunnel> {
        self.cfg
            .lock()
            .unwrap()
            .tunnels
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| CmdError::new("notFound", tr!("err.notFound")))
    }

    fn persist(&self, f: impl FnOnce(&mut AppConfig)) -> CmdResult<()> {
        {
            let mut cfg = self.cfg.lock().unwrap();
            let mut next = cfg.clone();
            f(&mut next);
            self.store.save(&next)?;
            *cfg = next;
        }
        self.emit_state();
        Ok(())
    }

    pub fn validate(&self, t: &Tunnel) -> model::Validation {
        model::validate(t, &self.cfg.lock().unwrap().tunnels)
    }

    pub fn save_tunnel(&self, mut t: Tunnel) -> CmdResult<Tunnel> {
        t.name = t.name.trim().to_string();
        t.ssh_host = t.ssh_host.trim().to_string();
        for f in &mut t.forwards {
            f.dest_host = f.dest_host.trim().to_string();
            f.bind_address = f.bind_address.trim().to_string();
        }
        t.ssh_config_file = t.ssh_config_file.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let v = self.validate(&t);
        if !v.errors.is_empty() {
            let mut e = CmdError::new("validation", tr!("err.validation"));
            e.fields = Some(v.errors);
            return Err(e);
        }
        let is_new = t.id.is_empty();
        if is_new {
            t.id = uuid::Uuid::new_v4().to_string();
        }
        let saved = t.clone();
        self.persist(|cfg| match cfg.tunnels.iter_mut().find(|x| x.id == t.id) {
            Some(x) => *x = t,
            None => cfg.tunnels.push(t),
        })?;
        self.log(
            Level::Info,
            Some(&saved.id),
            tr!(if is_new { "log.tunnelAdded" } else { "log.tunnelUpdated" }, name = saved.name),
        );
        Ok(saved)
    }

    /// 匯入通道：一律建立新項目、不自動連線；與現有通道完全相同或設定不正確的會略過
    pub fn import_tunnels(&self, list: Vec<Tunnel>) -> ImportResult {
        let mut r = ImportResult::default();
        for mut t in list {
            let exists = self.cfg.lock().unwrap().tunnels.iter().any(|x| {
                x.name == t.name.trim() && x.ssh_host == t.ssh_host.trim() && x.forwards == t.forwards
            });
            if exists {
                r.skipped += 1;
                continue;
            }
            t.id.clear();
            t.connect_on_launch = false;
            match self.save_tunnel(t) {
                Ok(_) => r.imported += 1,
                Err(_) => r.skipped += 1,
            }
        }
        r
    }

    pub fn duplicate_tunnel(&self, id: &str) -> CmdResult<Tunnel> {
        let mut t = self.tunnel(id)?;
        t.id.clear();
        t.name = tr!("tunnel.copyName", name = t.name);
        t.connect_on_launch = false;
        self.save_tunnel(t)
    }

    /// 刪除前先停止連線，避免設定消失但程序仍在執行
    pub async fn delete_tunnel(self: &Arc<Self>, id: &str) -> CmdResult<()> {
        let name = self.tunnel(id)?.name;
        self.disconnect(id).await?;
        self.slots.lock().unwrap().remove(id);
        self.persist(|cfg| cfg.tunnels.retain(|t| t.id != id))?;
        self.log(Level::Info, None, tr!("log.tunnelDeleted", name = name));
        Ok(())
    }

    pub fn set_prefs(&self, prefs: model::Prefs) -> CmdResult<()> {
        let old = crate::i18n::current();
        let language = prefs.language.clone();
        self.persist(|cfg| cfg.prefs = prefs)?;
        let lang = crate::i18n::set_language(language.as_deref());
        if lang != old {
            crate::tray::refresh_language(&self.app);
            self.emit_state();
        }
        // Also resynchronize windows when selecting the already active language.
        let _ = self.app.emit("language-changed", lang);
        Ok(())
    }

    pub fn ssh_path(&self) -> CmdResult<PathBuf> {
        let custom = self.cfg.lock().unwrap().prefs.ssh_path.clone();
        ssh_bin::locate(custom.as_deref()).map_err(|m| CmdError::new("sshMissing", m))
    }

    // ───────────── 連線操作 ─────────────

    fn active_conflicts(&self, t: &Tunnel) -> Vec<ConflictInfo> {
        let names: HashMap<String, String> =
            self.cfg.lock().unwrap().tunnels.iter().map(|x| (x.id.clone(), x.name.clone())).collect();
        self.slots
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, s)| *id != &t.id && s.rt.status.active())
            .filter_map(|(id, s)| {
                let a = s.rt.applied.as_ref()?;
                let endpoints = model::overlapping_endpoints(t, a);
                (!endpoints.is_empty()).then(|| ConflictInfo {
                    id: id.clone(),
                    name: names.get(id).cloned().unwrap_or_default(),
                    endpoint: endpoints.join(", "),
                })
            })
            .collect()
    }

    pub async fn connect(self: &Arc<Self>, id: &str) -> CmdResult<()> {
        let op = self.op_lock(id);
        let _guard = op.lock().await;
        self.connect_locked(id)
    }

    fn connect_locked(self: &Arc<Self>, id: &str) -> CmdResult<()> {
        let t = self.tunnel(id)?;
        if self.status(id).active() {
            return Ok(());
        }
        let conflicts = self.active_conflicts(&t);
        if !conflicts.is_empty() {
            let mut e = CmdError::new(
                "conflict",
                tr!("err.conflict", endpoint = conflicts[0].endpoint, name = conflicts[0].name),
            );
            e.conflicts = Some(conflicts);
            return Err(e);
        }
        if let Err(e) = self.ssh_path() {
            self.set_rt(id, |rt| {
                rt.status = Status::Failed;
                rt.error_kind = Some(ErrorKind::SshMissing);
                rt.message = Some(e.message.clone());
            });
            return Err(e);
        }
        let cancel = CancellationToken::new();
        {
            let mut slots = self.slots.lock().unwrap();
            let slot = slots.entry(id.to_string()).or_default();
            slot.rt = Runtime { status: Status::Connecting, since: now(), applied: Some(t.clone()), ..Default::default() };
            slot.cancel = Some(cancel.clone());
            slot.task = Some(tokio::spawn(self.clone().supervise(t.clone(), cancel)));
        }
        self.log(Level::Info, Some(id), tr!("log.connecting", name = t.name, endpoint = t.local_endpoints(), host = t.ssh_host));
        self.emit_state();
        Ok(())
    }

    pub async fn disconnect(self: &Arc<Self>, id: &str) -> CmdResult<()> {
        let op = self.op_lock(id);
        let _guard = op.lock().await;
        self.disconnect_locked(id).await;
        Ok(())
    }

    async fn disconnect_locked(self: &Arc<Self>, id: &str) {
        let (cancel, task, was_active) = {
            let mut slots = self.slots.lock().unwrap();
            let Some(slot) = slots.get_mut(id) else { return };
            (slot.cancel.take(), slot.task.take(), slot.rt.status.active())
        };
        if was_active {
            self.set_rt(id, |rt| rt.status = Status::Stopping);
        }
        if let Some(a) = self.askpass.get() {
            a.cancel_for(id);
        }
        if let Some(c) = cancel {
            c.cancel();
        }
        if let Some(t) = task {
            let _ = tokio::time::timeout(Duration::from_secs(10), t).await;
        }
        self.set_rt(id, |rt| {
            *rt = Runtime { status: Status::Disconnected, ..Default::default() };
        });
        if was_active {
            self.log(Level::Info, Some(id), tr!("log.stopped"));
        }
    }

    /// 套用新設定：停止後以目前儲存的設定重新連接
    pub async fn restart(self: &Arc<Self>, id: &str) -> CmdResult<()> {
        let op = self.op_lock(id);
        let _guard = op.lock().await;
        self.disconnect_locked(id).await;
        self.connect_locked(id)
    }

    /// 停止占用相同入口的通道並連接目標；失敗時恢復原連線
    pub async fn switch_to(self: &Arc<Self>, id: &str) -> CmdResult<()> {
        let t = self.tunnel(id)?;
        let previous: Vec<String> = self.active_conflicts(&t).into_iter().map(|c| c.id).collect();
        for p in &previous {
            self.disconnect(p).await?;
        }
        self.log(Level::Info, Some(id), tr!("log.switching", name = t.name));
        let result = match self.connect(id).await {
            Ok(()) => self.wait_connected(id).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            self.disconnect(id).await?;
            for p in &previous {
                let _ = self.connect(p).await;
            }
            let key = if previous.is_empty() { "err.switchFailed" } else { "err.switchFailedRestored" };
            let msg = tr!(key, error = e.message);
            self.log(Level::Warn, Some(id), msg.clone());
            return Err(CmdError::new("switchFailed", msg));
        }
        Ok(())
    }

    async fn wait_connected(&self, id: &str) -> CmdResult<()> {
        let mut deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, msg) = {
                let slots = self.slots.lock().unwrap();
                let rt = slots.get(id).map(|s| s.rt.clone()).unwrap_or_default();
                (rt.status, rt.message)
            };
            match status {
                Status::Connected => return Ok(()),
                Status::Failed | Status::Disconnected | Status::Reconnecting => {
                    return Err(CmdError::new("failed", msg.unwrap_or_else(|| tr!("err.connectFailed"))))
                }
                Status::WaitingAuth => deadline = Instant::now() + Duration::from_secs(60),
                _ => {}
            }
            if Instant::now() > deadline {
                return Err(CmdError::new("timeout", tr!("msg.establishTimeout")));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub async fn stop_all(self: &Arc<Self>) {
        let ids: Vec<String> =
            self.slots.lock().unwrap().iter().filter(|(_, s)| s.rt.status.active()).map(|(k, _)| k.clone()).collect();
        let tasks: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let core = self.clone();
                tokio::spawn(async move { core.disconnect(&id).await })
            })
            .collect();
        for t in tasks {
            let _ = t.await;
        }
    }

    /// 離開程式前呼叫：停止所有通道並確保程序已清理
    pub async fn shutdown(self: &Arc<Self>) {
        self.log(Level::Info, None, tr!("log.quitting"));
        self.stop_all().await;
        self.kill_all_sync();
    }

    pub fn kill_all_sync(&self) {
        for (_, pgid) in self.pgids.lock().unwrap().drain() {
            proc::kill_group(pgid);
        }
        let _ = std::fs::remove_file(self.pid_file());
    }

    fn pid_file(&self) -> PathBuf {
        self.data_dir.join("running.pids")
    }

    fn track_pgid(&self, id: &str, pgid: Option<i32>) {
        let mut map = self.pgids.lock().unwrap();
        match pgid {
            Some(p) if p > 0 => {
                map.insert(id.to_string(), p);
            }
            _ => {
                map.remove(id);
            }
        }
        if cfg!(unix) {
            let text: String = map.values().map(|p| format!("{p}\n")).collect();
            let _ = std::fs::write(self.pid_file(), text);
        }
    }

    // ───────────── 監督與重連 ─────────────

    async fn supervise(self: Arc<Self>, t: Tunnel, cancel: CancellationToken) {
        let id = t.id.clone();
        let mut attempt: u32 = 0;
        loop {
            let a = self.run_once(&t, &cancel, false).await;
            let (kind, message, connected_for) = match a.outcome {
                Outcome::Cancelled | Outcome::Tested(_) => return,
                Outcome::Exited { kind, message, connected_for } => (kind, message, connected_for),
            };
            if connected_for.is_some_and(|d| d > STABLE_AFTER) {
                attempt = 0;
            }
            let was_connected = connected_for.is_some();
            let retry = t.auto_reconnect && (kind == ErrorKind::Network || (kind == ErrorKind::Unknown && was_connected));
            if !retry {
                let msg = if was_connected && kind == ErrorKind::Network {
                    tr!("msg.noAutoReconnect", message = message)
                } else {
                    message
                };
                self.log(Level::Error, Some(&id), tr!("log.failed", error = msg));
                self.set_rt(&id, |rt| {
                    rt.status = Status::Failed;
                    rt.error_kind = Some(kind);
                    rt.message = Some(msg);
                    rt.next_retry_at = None;
                });
                return;
            }
            let delay = Duration::from_secs(BACKOFF[(attempt as usize).min(BACKOFF.len() - 1)]);
            attempt += 1;
            let retry_at = chrono::Local::now() + chrono::Duration::from_std(delay).unwrap_or_default();
            self.log(Level::Warn, Some(&id), tr!("log.retrying", message = message, seconds = delay.as_secs(), attempt = attempt));
            self.set_rt(&id, |rt| {
                rt.status = Status::Reconnecting;
                rt.error_kind = Some(kind);
                rt.message = Some(message);
                rt.attempt = attempt;
                rt.next_retry_at = Some(retry_at.to_rfc3339());
                rt.dest_check = None;
            });
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
                // 系統睡眠喚醒時立即重試
                _ = self.wake.notified() => {}
            }
            self.set_rt(&id, |rt| {
                rt.status = Status::Connecting;
                rt.next_retry_at = None;
            });
        }
    }

    /// 執行一次 ssh；測試模式在建立並檢查目的服務後即結束
    async fn run_once(self: &Arc<Self>, t: &Tunnel, cancel: &CancellationToken, test: bool) -> Attempt {
        let id = t.id.as_str();
        let mut att = Attempt {
            outcome: Outcome::Exited { kind: ErrorKind::Unknown, message: String::new(), connected_for: None },
            authenticated: false,
            forwarded: false,
        };
        let fail = |mut att: Attempt, kind, message: String| {
            att.outcome = Outcome::Exited { kind, message, connected_for: None };
            att
        };

        if let Some((kind, msg)) = precheck_port(t) {
            return fail(att, kind, msg);
        }
        let ssh = match self.ssh_path() {
            Ok(p) => p,
            Err(e) => return fail(att, ErrorKind::SshMissing, e.message),
        };
        self.auth_cancelled.lock().unwrap().remove(id);
        self.auto_answered.lock().unwrap().remove(id);

        let mut cmd = proc::tunnel_command(&ssh);
        // -vv 才會輸出通道開啟確認（open confirm），用來判斷目的服務是否可連接
        cmd.args(["-N", "-vv"]);
        for opt in [
            "ExitOnForwardFailure=yes",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=3",
            "ConnectTimeout=15",
            "BatchMode=no",
            // 不與外部 SSH 工作共用連線，也不自行背景化，以免停止時影響其他程序或失去追蹤
            "ControlMaster=no",
            "ControlPath=none",
            "ForkAfterAuthentication=no",
        ] {
            cmd.arg("-o").arg(opt);
        }
        for f in &t.forwards {
            cmd.arg("-L").arg(f.spec());
        }
        if let Some(f) = t.ssh_config_file.as_deref().filter(|f| !f.is_empty()) {
            cmd.arg("-F").arg(f);
        }
        cmd.arg("--").arg(&t.ssh_host);

        if let (Some(a), Ok(exe)) = (self.askpass.get(), std::env::current_exe()) {
            cmd.env("SSH_ASKPASS", exe)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env(askpass::ENV_FLAG, "1")
                .env(askpass::ENV_ADDR, &a.addr)
                .env(askpass::ENV_TOKEN, &a.token)
                .env(askpass::ENV_TUNNEL, id);
            if cfg!(unix) && std::env::var_os("DISPLAY").is_none() {
                cmd.env("DISPLAY", ":0");
            }
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return fail(att, ErrorKind::SshMissing, tr!("err.spawnFailed", error = e)),
        };
        let kill = |guard: &Option<proc::ProcGuard>| {
            if let Some(g) = guard {
                g.kill();
            }
        };
        let guard = match proc::ProcGuard::attach(&child) {
            Ok(g) => Some(g),
            Err(e) => {
                self.log(Level::Warn, Some(id), tr!("log.trackFailed", error = e));
                None
            }
        };
        self.track_pgid(id, guard.as_ref().map(|g| g.id()));
        // Windows 以暫停狀態啟動，放進 Job 後才繼續執行
        if let Err(e) = proc::resume(&child) {
            kill(&guard);
            let _ = child.kill().await;
            self.track_pgid(id, None);
            return fail(att, ErrorKind::Unknown, tr!("err.spawnFailed", error = e));
        }

        let stderr = child.stderr.take().expect("stderr piped");
        // ssh 在 Windows 以系統字碼頁輸出錯誤訊息，因此逐行讀取位元組再解碼
        let mut reader = tokio::io::BufReader::new(stderr);
        let mut raw = Vec::new();
        let mut recent: Vec<String> = vec![];
        let mut connected_at: Option<Instant> = None;
        let mut deadline = Instant::now() + ESTABLISH_TIMEOUT;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut timed_out = false;
        // 測試模式的目的檢查在背景執行，期間繼續讀取 ssh 輸出以取得通道確認／失敗訊息
        let mut test_check: Option<JoinHandle<DestCheck>> = None;

        loop {
            let checking = test_check.is_some();
            tokio::select! {
                _ = cancel.cancelled() => {
                    if let Some(h) = test_check.take() { h.abort(); }
                    kill(&guard);
                    let _ = child.kill().await;
                    self.track_pgid(id, None);
                    att.outcome = Outcome::Cancelled;
                    return att;
                }
                dest = async { test_check.as_mut().expect("checking").await }, if checking => {
                    let dest = dest.unwrap_or_else(|e| DestCheck { ok: false, message: e.to_string(), at: now() });
                    kill(&guard);
                    let _ = child.kill().await;
                    self.track_pgid(id, None);
                    att.outcome = Outcome::Tested(dest);
                    return att;
                }
                _ = tick.tick() => {
                    if connected_at.is_none() {
                        if self.auth_pending.lock().unwrap().contains(id) {
                            deadline = Instant::now() + ESTABLISH_TIMEOUT;
                        } else if Instant::now() > deadline {
                            timed_out = true;
                            kill(&guard);
                            let _ = child.start_kill();
                        }
                    }
                }
                n = reader.read_until(b'\n', &mut raw) => {
                    if !matches!(n, Ok(n) if n > 0) { break; }
                    let line = decode_line(&raw);
                    raw.clear();
                    if line.is_empty() { continue; }
                    let debug = line.starts_with("debug");
                    let l = line.to_ascii_lowercase();
                    self.track_probe_channel(id, &line);
                    if l.contains("authenticated to ") {
                        att.authenticated = true;
                    }
                    if l.contains("local connections to") || l.contains("local forwarding listening on") {
                        att.forwarded = true;
                    }
                    if let Some(pos) = l.find("open failed:") {
                        self.log(Level::Warn, Some(id), tr!("log.destOpenFailed", error = line[pos + 12..].trim()));
                    } else if line.starts_with("debug2") || line.starts_with("debug3") {
                        // 只用於判斷，不寫入日誌
                    } else if !test || !debug {
                        self.log(if debug { Level::Debug } else { Level::Info }, Some(id), line.clone());
                    }
                    if !line.starts_with("debug2") {
                        recent.push(line);
                    }
                    if recent.len() > 60 { recent.remove(0); }

                    if connected_at.is_none() && att.authenticated && att.forwarded && probe_listen(t).await {
                        connected_at = Some(Instant::now());
                        if test {
                            let (core, tid, tt) = (self.clone(), id.to_string(), t.clone());
                            test_check = Some(tokio::spawn(async move { core.check_destination_raw(&tid, &tt).await }));
                            continue;
                        }
                        for f in &t.forwards {
                            self.log(Level::Info, Some(id), tr!("log.established", endpoint = f.local_endpoint(), dest = f.destination()));
                        }
                        self.set_rt(id, |rt| {
                            rt.status = Status::Connected;
                            rt.message = None;
                            rt.error_kind = None;
                            rt.attempt = 0;
                            rt.connected_at = Some(now());
                        });
                        let core = self.clone();
                        let tid = id.to_string();
                        tokio::spawn(async move { core.check_destination(&tid).await; });
                    }
                }
            }
        }

        // stderr 結束代表 ssh 已結束（或即將結束）
        if let Some(h) = test_check.take() {
            h.abort();
            self.probes.lock().unwrap().remove(id);
        }
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        kill(&guard);
        self.track_pgid(id, None);
        if cancel.is_cancelled() {
            att.outcome = Outcome::Cancelled;
            return att;
        }
        let code = status.ok().and_then(|s| s.ok()).and_then(|s| s.code());
        let (kind, message) = if self.auth_cancelled.lock().unwrap().remove(id) {
            (ErrorKind::Cancelled, tr!("msg.authCancelled"))
        } else if timed_out {
            (ErrorKind::Network, tr!("msg.establishTimeout"))
        } else {
            classify(&recent, code, connected_at.is_some())
        };
        att.outcome = Outcome::Exited { kind, message, connected_for: connected_at.map(|c| c.elapsed()) };
        att
    }

    // ───────────── 目的服務檢查與測試 ─────────────

    pub async fn check_destination(self: &Arc<Self>, id: &str) -> Option<DestCheck> {
        let applied = {
            let slots = self.slots.lock().unwrap();
            let s = slots.get(id)?;
            if s.rt.status != Status::Connected {
                return None;
            }
            s.rt.applied.clone()?
        };
        let check = self.check_destination_raw(id, &applied).await;
        self.log(
            if check.ok { Level::Info } else { Level::Warn },
            Some(id),
            tr!("log.destCheck", message = check.message),
        );
        self.set_rt(id, |rt| rt.dest_check = Some(check.clone()));
        Some(check)
    }

    /// 依序檢查每組轉發的目的服務；全部可連接才算成功，訊息列出每組結果（失敗時只列失敗者）
    async fn check_destination_raw(&self, id: &str, t: &Tunnel) -> DestCheck {
        let mut results = vec![];
        for f in &t.forwards {
            results.push(self.check_forward(id, f).await);
        }
        let ok = results.iter().all(|(ok, _)| *ok);
        let message = results
            .into_iter()
            .filter(|(r, _)| ok || !*r)
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
            .join("\n");
        DestCheck { ok, message, at: now() }
    }

    /// 透過本機入口開啟一條連線，等待 ssh 回報「這條連線」的通道結果：
    /// 伺服器確認開啟（open confirm）代表目的服務已接受 TCP 連線；
    /// open failed 或本機連線被關閉代表目的服務無法連接。
    /// 以通道編號追蹤，使用者程式同時經由通道的連線不會影響判斷。
    async fn check_forward(&self, id: &str, f: &Forward) -> (bool, String) {
        let target = f.destination();
        let addr = (f.probe_address(), f.local_port);
        // 先登記再連線，ssh 為這條連線建立的下一個 direct-tcpip 通道就是檢查用的通道
        self.probes.lock().unwrap().insert(id.to_string(), ChanProbe::Waiting);
        let stream = tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr)).await;
        let Ok(Ok(mut stream)) = stream else {
            self.probes.lock().unwrap().remove(id);
            return (false, tr!("dest.localUnreachable", endpoint = f.local_endpoint()));
        };
        let probe = || self.probes.lock().unwrap().get(id).cloned();
        // 部分伺服器（例如 Windows 版 sshd）會先確認通道、之後才回報連線失敗，
        // 因此確認後仍須觀察一段時間，期間連線被關閉即視為失敗
        const OBSERVE: Duration = Duration::from_secs(4);
        let started = Instant::now();
        let deadline = started + Duration::from_secs(12);
        let mut buf = [0u8; 64];
        let outcome = loop {
            if Instant::now() >= deadline {
                break (false, tr!("dest.noResponse", target = target));
            }
            if let Some(ChanProbe::Failed(m)) = probe() {
                break (false, tr!("dest.failed", target = target, error = m));
            }
            match tokio::time::timeout(Duration::from_millis(150), stream.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    break (
                        false,
                        match probe() {
                            Some(ChanProbe::Failed(m)) => tr!("dest.failed", target = target, error = m),
                            _ => tr!("dest.closed", target = target),
                        },
                    );
                }
                Ok(Ok(_)) => break (true, tr!("dest.responded", target = target)),
                Err(_) => {}
            }
            if started.elapsed() >= OBSERVE && probe() == Some(ChanProbe::Confirmed) {
                break (true, tr!("dest.accepted", target = target));
            }
        };
        self.probes.lock().unwrap().remove(id);
        outcome
    }

    /// 依 ssh 的通道訊息更新目的服務檢查的進度；其他連線的通道一律忽略
    fn track_probe_channel(&self, id: &str, line: &str) {
        let mut probes = self.probes.lock().unwrap();
        let Some(state) = probes.get_mut(id) else { return };
        let Some((n, rest)) = channel_event(line) else { return };
        match state.clone() {
            ChanProbe::Waiting if rest.starts_with("new") && rest.contains("direct-tcpip") => {
                *state = ChanProbe::Assigned(n);
            }
            ChanProbe::Assigned(m) if m == n => {
                if rest.starts_with("open confirm") {
                    *state = ChanProbe::Confirmed;
                } else if let Some(err) = rest.strip_prefix("open failed:") {
                    *state = ChanProbe::Failed(err.trim().to_string());
                }
            }
            _ => {}
        }
    }

    /// 以暫時的本機 port 測試設定，不影響正在執行的通道
    pub async fn test_tunnel(self: &Arc<Self>, mut t: Tunnel) -> CmdResult<TestResult> {
        let v = model::validate(&t, &[]);
        if !v.errors.is_empty() {
            let mut e = CmdError::new("validation", tr!("err.validation"));
            e.fields = Some(v.errors);
            return Err(e);
        }
        // 先保留所有暫時 port 再一起釋放，避免多組轉發拿到相同的 port
        let listeners = (0..t.forwards.len())
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0"))
            .collect::<std::io::Result<Vec<_>>>()
            .and_then(|ls| ls.iter().map(|l| l.local_addr().map(|a| a.port())).collect::<std::io::Result<Vec<_>>>())
            .map_err(|e| CmdError::new("error", tr!("err.testPort", error = e)))?;
        let name = tr!("test.name", name = if t.name.trim().is_empty() { &t.ssh_host } else { t.name.trim() });
        t.id = format!("test-{}", uuid::Uuid::new_v4().simple());
        for (f, port) in t.forwards.iter_mut().zip(listeners) {
            f.bind_address = "127.0.0.1".into();
            f.local_port = port;
        }
        t.ssh_config_file = t.ssh_config_file.filter(|s| !s.trim().is_empty());
        self.temp_names.lock().unwrap().insert(t.id.clone(), (name.clone(), t.ssh_host.clone()));
        self.log(Level::Info, None, tr!("log.testing", name = name));

        let cancel = CancellationToken::new();
        let a = tokio::time::timeout(Duration::from_secs(600), self.run_once(&t, &cancel, true)).await;
        self.temp_names.lock().unwrap().remove(&t.id);
        let a = a.map_err(|_| CmdError::new("timeout", tr!("err.testTimeout")))?;

        let ok = |m: String| Stage { status: "ok", message: m };
        let failed = |m: String| Stage { status: "failed", message: m };
        let skipped = || Stage { status: "skipped", message: tr!("test.skipped") };
        let r = match a.outcome {
            Outcome::Tested(dest) => TestResult {
                ssh: ok(tr!("test.sshOk")),
                forward: ok(tr!("test.forwardOk")),
                destination: if dest.ok { ok(dest.message) } else { failed(dest.message) },
            },
            Outcome::Exited { message, .. } if !a.authenticated => {
                TestResult { ssh: failed(message), forward: skipped(), destination: skipped() }
            }
            Outcome::Exited { message, .. } => {
                TestResult { ssh: ok(tr!("test.sshOk")), forward: failed(message), destination: skipped() }
            }
            Outcome::Cancelled => {
                TestResult { ssh: failed(tr!("test.cancelled")), forward: skipped(), destination: skipped() }
            }
        };
        self.log(Level::Info, None, tr!("log.testResult", ssh = r.ssh.status, forward = r.forward.status, dest = r.destination.status));
        Ok(r)
    }

    // ───────────── 睡眠恢復 ─────────────

    fn spawn_sleep_watchdog(self: &Arc<Self>) {
        let core = Arc::downgrade(self);
        tokio::spawn(async move {
            let step = Duration::from_secs(5);
            loop {
                let before = std::time::SystemTime::now();
                tokio::time::sleep(step).await;
                let Some(core) = core.upgrade() else { return };
                let gap = std::time::SystemTime::now().duration_since(before).unwrap_or_default();
                if gap > step + Duration::from_secs(20) {
                    core.log(Level::Info, None, tr!("log.resumed", seconds = gap.as_secs()));
                    core.wake.notify_waiters();
                    let connected: Vec<String> = core
                        .slots
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(_, s)| s.rt.status == Status::Connected)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for id in connected {
                        let c = core.clone();
                        tokio::spawn(async move { c.check_destination(&id).await });
                    }
                }
            }
        });
    }
}

impl PromptSink for Core {
    fn tunnel_name(&self, tunnel_id: &str) -> Option<String> {
        if let Some((n, _)) = self.temp_names.lock().unwrap().get(tunnel_id) {
            return Some(n.clone());
        }
        self.cfg.lock().unwrap().tunnels.iter().find(|t| t.id == tunnel_id).map(|t| t.name.clone())
    }

    fn auto_answer(&self, p: &Prompt) -> Option<String> {
        if p.kind != crate::askpass::PromptKind::Password {
            return None;
        }
        let alias = match self.temp_names.lock().unwrap().get(&p.tunnel_id) {
            Some((_, host)) => host.clone(),
            None => self.cfg.lock().unwrap().tunnels.iter().find(|t| t.id == p.tunnel_id)?.ssh_host.clone(),
        };
        let login = match crate::credentials::load(&alias) {
            Ok(Some(l)) if l.matches_prompt(&p.message) => l,
            Ok(_) => return None,
            Err(e) => {
                self.log(Level::Warn, Some(&p.tunnel_id), format!("{e:#}"));
                return None;
            }
        };
        if !self.auto_answered.lock().unwrap().insert(p.tunnel_id.clone()) {
            self.log(Level::Warn, Some(&p.tunnel_id), tr!("log.savedPasswordRejected"));
            return None;
        }
        self.log(Level::Info, Some(&p.tunnel_id), tr!("log.autoPassword"));
        Some(login.password)
    }

    fn prompt_opened(&self, p: &Prompt) {
        self.auth_pending.lock().unwrap().insert(p.tunnel_id.clone());
        self.logger.push(Level::Info, Some(&p.tunnel_id), tr!("log.waitingAuth", kind = format!("{:?}", p.kind)));
        self.set_rt(&p.tunnel_id, |rt| {
            if rt.status == Status::Connecting {
                rt.status = Status::WaitingAuth;
            }
        });
        crate::windows::open_auth(&self.app, p);
    }

    fn prompt_closed(&self, p: &Prompt, answered: bool) {
        self.auth_pending.lock().unwrap().remove(&p.tunnel_id);
        if !answered {
            self.auth_cancelled.lock().unwrap().insert(p.tunnel_id.clone());
        }
        self.set_rt(&p.tunnel_id, |rt| {
            if rt.status == Status::WaitingAuth {
                rt.status = Status::Connecting;
            }
        });
        crate::windows::close_auth(&self.app, p);
    }
}

/// 解碼一行 ssh 輸出；ssh 會把非 ASCII 位元組轉成 \ooo 八進位跳脫字元
fn decode_line(raw: &[u8]) -> String {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let oct = raw.get(i + 1..i + 4).filter(|d| raw[i] == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match oct {
            Some(d) => {
                bytes.push(((d[0] - b'0') << 6) | ((d[1] - b'0') << 3) | (d[2] - b'0'));
                i += 4;
            }
            None => {
                bytes.push(raw[i]);
                i += 1;
            }
        }
    }
    let text = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => proc::decode_system(e.as_bytes()),
    };
    text.trim_end().to_string()
}

/// 啟動前確認每個本機 port 可綁定；外部程序占用時不終止它
fn precheck_port(t: &Tunnel) -> Option<(ErrorKind, String)> {
    t.forwards.iter().find_map(|f| {
        let bind = model::normalize_bind(&f.bind_address);
        match std::net::TcpListener::bind((bind.as_str(), f.local_port)) {
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Some((
                ErrorKind::PortInUse,
                tr!("err.portInUse", endpoint = f.local_endpoint()),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some((
                ErrorKind::PortReserved,
                tr!("err.portReserved", endpoint = f.local_endpoint(), error = e),
            )),
            Err(_) => None,
        }
    })
}

/// 所有本機入口都已開始監聽。以嘗試綁定同一位址判斷，不建立連線，
/// 避免每次連上時都經由通道多連一次目的服務；無法判斷時才改用連線檢查。
async fn probe_listen(t: &Tunnel) -> bool {
    for f in &t.forwards {
        let bind = model::normalize_bind(&f.bind_address);
        let listening = match std::net::TcpListener::bind((bind.as_str(), f.local_port)) {
            Ok(_) => false,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => true,
            Err(_) => {
                let addr = (f.probe_address(), f.local_port);
                matches!(tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr)).await, Ok(Ok(_)))
            }
        };
        if !listening {
            return false;
        }
    }
    !t.forwards.is_empty()
}

/// 依 ssh 輸出分類錯誤；只有網路類錯誤會自動重試
// 各訊息分支刻意分開列出，即使結果相同也比較好對照 ssh 的輸出
#[allow(clippy::if_same_then_else)]
fn classify(lines: &[String], code: Option<i32>, was_connected: bool) -> (ErrorKind, String) {
    let all = lines.join("\n").to_ascii_lowercase();
    let has = |s: &str| all.contains(s);
    // 只取像錯誤訊息的最後一行作為補充說明，略過驗證成功等一般訊息
    let last = lines
        .iter()
        .rev()
        .find(|l| {
            !l.starts_with("debug")
                && !l.starts_with("Authenticated to")
                && !l.starts_with("Warning: Permanently added")
                && !l.starts_with("Transferred:")
        })
        .cloned()
        .unwrap_or_default();
    use ErrorKind::*;
    let (kind, msg) = if has("remote host identification has changed") {
        (HostKey, "cls.hostKeyChanged")
    } else if has("host key verification failed") {
        (HostKey, "cls.hostKeyRejected")
    } else if has("permission denied") || has("too many authentication failures") {
        (Auth, "cls.auth")
    } else if has("bad configuration option")
        || has("no argument after keyword")
        || has("can't open user config file")
        || has("unsupported option")
        || has("terminating, ")
    {
        (Config, "cls.config")
    } else if has("address already in use") || has("cannot listen to port") || has("could not request local forwarding") {
        (PortInUse, "cls.portInUse")
    } else if has("could not resolve hostname") {
        (Network, "cls.resolve")
    } else if has("timeout, server") || has("not responding") {
        (Network, "cls.keepalive")
    } else if has("timed out") {
        (Network, "cls.timeout")
    } else if has("connection refused") && !was_connected {
        (Network, "cls.refused")
    } else if has("network is unreachable") || has("no route to host") {
        (Network, "cls.unreachable")
    } else if has("connection reset") || has("broken pipe") || has("connection closed") || has("client_loop") {
        (Network, "cls.disconnected")
    } else if was_connected {
        (Network, "cls.disconnected")
    } else {
        (Unknown, "cls.unexpected")
    };
    let msg = tr!(msg);
    let text = if !last.is_empty() {
        tr!("cls.withDetail", message = msg, detail = last)
    } else if let Some(c) = code {
        tr!("cls.withExitCode", message = msg, code = c)
    } else {
        msg
    };
    (kind, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_octal_escapes() {
        assert_eq!(decode_line(br"abc \101\102"), "abc AB");
        assert_eq!(decode_line("無法\n".as_bytes()), "無法");
    }

    #[test]
    fn parses_channel_events() {
        assert_eq!(channel_event("debug1: channel 3: new direct-tcpip [direct-tcpip] (inactive timeout: 0)"), Some((3, "new direct-tcpip [direct-tcpip] (inactive timeout: 0)")));
        assert_eq!(channel_event("debug1: channel 12: new [direct-tcpip]"), Some((12, "new [direct-tcpip]")));
        assert_eq!(channel_event("debug2: channel 3: open confirm rwindow 2097152 rmax 32768"), Some((3, "open confirm rwindow 2097152 rmax 32768")));
        assert_eq!(channel_event("debug1: Connection to port 1433 forwarding to 127.0.0.1 port 1433 requested."), None);
    }

    #[test]
    fn classifies_errors() {
        let l = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(classify(&l(&["user@h: Permission denied (publickey)."]), Some(255), false).0, ErrorKind::Auth);
        assert_eq!(classify(&l(&["Host key verification failed."]), Some(255), false).0, ErrorKind::HostKey);
        assert_eq!(classify(&l(&["Bad configuration option: foo"]), Some(255), false).0, ErrorKind::Config);
        let (k, m) = classify(&l(&["Authenticated to h ([1.2.3.4]:22) using \"publickey\"."]), None, true);
        assert_eq!(k, ErrorKind::Network);
        assert_eq!(m, tr!("cls.disconnected"));
    }
}
