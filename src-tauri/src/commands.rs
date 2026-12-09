//! UI 可呼叫的限定核心操作；不提供任意指令執行入口。

use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::askpass::Prompt;
use crate::core::{CmdError, CmdResult, Core, DestCheck, TestResult, TunnelView};
use crate::logs::{Level, LogEntry};
use crate::model::{Prefs, Tunnel, Validation};
use crate::ssh_config::{self, FileSnapshot, HostEntry, HostForm};
use crate::ssh_bin::{self, SshInfo};

type Core_<'a> = State<'a, Arc<Core>>;

#[tauri::command]
pub fn get_state(core: Core_) -> Vec<TunnelView> {
    core.views()
}

/// 目前實際使用的語系（已解析「跟隨系統」）
#[tauri::command]
pub fn get_language() -> &'static str {
    crate::i18n::current()
}

#[tauri::command]
pub fn get_prefs(core: Core_) -> Prefs {
    core.config().prefs
}

#[tauri::command]
pub fn validate_tunnel(core: Core_, tunnel: Tunnel) -> Validation {
    core.validate(&tunnel)
}

#[tauri::command]
pub fn save_tunnel(core: Core_, tunnel: Tunnel) -> CmdResult<Tunnel> {
    core.save_tunnel(tunnel)
}

#[tauri::command]
pub fn duplicate_tunnel(core: Core_, id: String) -> CmdResult<Tunnel> {
    core.duplicate_tunnel(&id)
}

/// 匯出所有通道到使用者選擇的 JSON 檔；取消時回傳 None
#[tauri::command]
pub async fn export_tunnels(app: AppHandle, window: tauri::WebviewWindow, core: Core_<'_>) -> CmdResult<Option<String>> {
    let text = crate::model::export_tunnels(&core.config().tunnels)?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_parent(&window)
        .set_title(crate::tr!("io.exportTitle"))
        .set_file_name("conduit-tunnels.json")
        .add_filter("JSON", &["json"])
        .save_file(move |file| {
            let _ = tx.send(file);
        });
    let Some(file) = rx.await.map_err(|e| CmdError::new("error", e.to_string()))? else { return Ok(None) };
    let path = file.into_path().map_err(|e| CmdError::new("error", e.to_string()))?;
    std::fs::write(&path, text).map_err(|e| CmdError::new("error", e.to_string()))?;
    core.log(Level::Info, None, crate::tr!("log.tunnelsExported", path = path.display()));
    Ok(Some(path.display().to_string()))
}

/// 從使用者選擇的 JSON 檔匯入通道；取消時回傳 None
#[tauri::command]
pub async fn import_tunnels(
    app: AppHandle,
    window: tauri::WebviewWindow,
    core: Core_<'_>,
) -> CmdResult<Option<crate::core::ImportResult>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_parent(&window)
        .set_title(crate::tr!("io.importTitle"))
        .add_filter("JSON", &["json"])
        .pick_file(move |file| {
            let _ = tx.send(file);
        });
    let Some(file) = rx.await.map_err(|e| CmdError::new("error", e.to_string()))? else { return Ok(None) };
    let path = file.into_path().map_err(|e| CmdError::new("error", e.to_string()))?;
    let text = std::fs::read_to_string(&path).map_err(|e| CmdError::new("error", e.to_string()))?;
    let list = crate::model::parse_tunnels(&text)
        .map_err(|e| CmdError::new("invalid", crate::tr!("import.invalid", error = format!("{e:#}"))))?;
    let r = core.import_tunnels(list);
    core.log(Level::Info, None, crate::tr!("log.tunnelsImported", imported = r.imported, skipped = r.skipped));
    Ok(Some(r))
}

#[tauri::command]
pub async fn delete_tunnel(core: Core_<'_>, id: String) -> CmdResult<()> {
    core.delete_tunnel(&id).await
}

#[tauri::command]
pub async fn connect_tunnel(core: Core_<'_>, id: String) -> CmdResult<()> {
    core.connect(&id).await
}

#[tauri::command]
pub async fn disconnect_tunnel(core: Core_<'_>, id: String) -> CmdResult<()> {
    core.disconnect(&id).await
}

#[tauri::command]
pub async fn switch_tunnel(core: Core_<'_>, id: String) -> CmdResult<()> {
    core.switch_to(&id).await
}

#[tauri::command]
pub async fn restart_tunnel(core: Core_<'_>, id: String) -> CmdResult<()> {
    core.restart(&id).await
}

#[tauri::command]
pub async fn stop_all(core: Core_<'_>) -> CmdResult<()> {
    core.stop_all().await;
    Ok(())
}

#[tauri::command]
pub async fn check_destination(core: Core_<'_>, id: String) -> CmdResult<Option<DestCheck>> {
    Ok(core.check_destination(&id).await)
}

#[tauri::command]
pub async fn test_tunnel(core: Core_<'_>, tunnel: Tunnel) -> CmdResult<TestResult> {
    core.test_tunnel(tunnel).await
}

#[tauri::command]
pub fn get_logs(core: Core_, tunnel_id: Option<String>) -> Vec<LogEntry> {
    core.logger.list(tunnel_id.as_deref())
}

#[tauri::command]
pub fn clear_logs(core: Core_) {
    core.logger.clear();
}

#[tauri::command]
pub fn open_log_dir(app: AppHandle, core: Core_) -> CmdResult<()> {
    app.opener()
        .open_path(core.logger.dir.display().to_string(), None::<&str>)
        .map_err(|e| CmdError::new("error", e.to_string()))
}

// ───────────── SSH 設定檔 ─────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostList {
    path: String,
    exists: bool,
    hosts: Vec<HostEntry>,
}

fn config_path(core: &Core, path: Option<String>) -> PathBuf {
    let path = path.filter(|p| !p.trim().is_empty()).or_else(|| core.config().prefs.ssh_config_path);
    ssh_config::resolve(path.as_deref())
}

#[tauri::command]
pub fn list_hosts(core: Core_, path: Option<String>) -> CmdResult<HostList> {
    let p = config_path(&core, path);
    Ok(HostList { path: p.display().to_string(), exists: p.exists(), hosts: ssh_config::list_hosts(&p)? })
}

#[tauri::command]
pub async fn effective_host(core: Core_<'_>, alias: String, path: Option<String>) -> CmdResult<Vec<(String, String)>> {
    let ssh = core.ssh_path()?;
    let p = config_path(&core, path);
    let cfg = p.exists().then_some(p);
    Ok(ssh_config::effective(&ssh, &alias, cfg.as_deref()).await?)
}

#[tauri::command]
pub fn read_ssh_config(core: Core_, path: Option<String>) -> CmdResult<FileSnapshot> {
    Ok(ssh_config::read(&config_path(&core, path))?)
}

#[tauri::command]
pub fn host_form(core: Core_, alias: String, path: Option<String>) -> CmdResult<Option<HostForm>> {
    let snap = ssh_config::read(&config_path(&core, path))?;
    Ok(ssh_config::read_form(&snap.content, &alias))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    base_hash: String,
    content: String,
    diff: String,
}

#[tauri::command]
pub fn preview_host_form(core: Core_, form: HostForm, path: Option<String>) -> CmdResult<Preview> {
    let snap = ssh_config::read(&config_path(&core, path))?;
    let content = ssh_config::apply_form(&snap.content, &form)?;
    Ok(Preview { diff: ssh_config::diff(&snap.content, &content), base_hash: snap.hash, content })
}

#[tauri::command]
pub fn preview_ssh_config(core: Core_, path: Option<String>, content: String) -> CmdResult<Preview> {
    let snap = ssh_config::read(&config_path(&core, path))?;
    Ok(Preview { diff: ssh_config::diff(&snap.content, &content), base_hash: snap.hash, content })
}

#[tauri::command]
pub async fn save_ssh_config(
    core: Core_<'_>,
    path: Option<String>,
    content: String,
    base_hash: String,
) -> CmdResult<Option<String>> {
    let p = config_path(&core, path);
    match core.ssh_path() {
        Ok(ssh) => ssh_config::validate_content(&ssh, &content, &core.data_dir.join("tmp")).await?,
        Err(_) => core.log(Level::Warn, None, crate::tr!("log.noSshSkipValidation")),
    }
    let backup = ssh_config::write(&p, &content, &base_hash, &core.data_dir.join("backups"))?;
    let msg = match &backup {
        Some(b) => crate::tr!("log.sshConfigUpdated", path = p.display(), backup = b.display()),
        None => crate::tr!("log.sshConfigCreated", path = p.display()),
    };
    core.log(Level::Info, None, msg);
    Ok(backup.map(|b| b.display().to_string()))
}

// ───────────── 主機密碼 ─────────────

#[tauri::command]
pub fn has_host_password(alias: String) -> CmdResult<bool> {
    Ok(crate::credentials::load(&alias)?.is_some())
}

/// 記住主機密碼；同時記下 ssh -G 解析出的帳號與主機，只在相同目標的提示時自動回答
#[tauri::command]
pub async fn set_host_password(core: Core_<'_>, alias: String, password: String, path: Option<String>) -> CmdResult<()> {
    if password.is_empty() || password.contains(['\r', '\n']) {
        return Err(CmdError::new("validation", crate::tr!("hostForm.passwordInvalid")));
    }
    let ssh = core.ssh_path()?;
    let p = config_path(&core, path);
    let cfg = p.exists().then_some(p);
    let eff: std::collections::HashMap<_, _> = ssh_config::effective(&ssh, &alias, cfg.as_deref()).await?.into_iter().collect();
    let login = crate::credentials::SavedLogin {
        user: eff.get("user").cloned().unwrap_or_default(),
        host: eff.get("hostname").cloned().unwrap_or_else(|| alias.clone()),
        password,
    };
    crate::credentials::save(&alias, &login)?;
    core.log(Level::Info, None, crate::tr!("log.passwordSaved", alias = alias));
    Ok(())
}

#[tauri::command]
pub fn delete_host_password(core: Core_, alias: String) -> CmdResult<()> {
    if crate::credentials::delete(&alias)? {
        core.log(Level::Info, None, crate::tr!("log.passwordDeleted", alias = alias));
    }
    Ok(())
}

// ───────────── 環境與偏好 ─────────────

#[tauri::command]
pub async fn generate_identity(core: Core_<'_>) -> CmdResult<crate::ssh_key::Identity> {
    let prefs = core.config().prefs;
    Ok(crate::ssh_key::generate(prefs.ssh_path.as_deref()).await?)
}

#[tauri::command]
pub async fn select_identity_file(app: AppHandle, window: tauri::WebviewWindow) -> CmdResult<Option<String>> {
    let dir = crate::ssh_key::ssh_dir()?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file()
        .set_parent(&window)
        .set_title(crate::tr!("hostForm.chooseIdentity"))
        .set_directory(dir)
        .pick_file(move |file| { let _ = tx.send(file); });
    let file = rx.await.map_err(|e| CmdError::new("error", e.to_string()))?;
    file.map(|file| file.into_path()
        .map(|path| crate::ssh_key::config_path(&path))
        .map_err(|e| CmdError::new("error", e.to_string())))
        .transpose()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvInfo {
    ssh: SshInfo,
    data_dir: String,
    log_dir: String,
    default_config: String,
    autostart: bool,
    version: String,
    platform: &'static str,
}

#[tauri::command]
pub async fn get_env(app: AppHandle, core: Core_<'_>) -> CmdResult<EnvInfo> {
    let prefs = core.config().prefs;
    Ok(EnvInfo {
        ssh: ssh_bin::info(prefs.ssh_path.as_deref()).await,
        data_dir: core.data_dir.display().to_string(),
        log_dir: core.logger.dir.display().to_string(),
        default_config: ssh_config::default_path().display().to_string(),
        autostart: crate::autostart::is_enabled(&app)
            .map_err(|e| CmdError::new("error", crate::tr!("err.autostart", error = e)))?,
        version: app.package_info().version.to_string(),
        platform: std::env::consts::OS,
    })
}

#[tauri::command]
pub fn set_prefs(core: Core_, prefs: Prefs) -> CmdResult<()> {
    core.set_prefs(prefs)
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> CmdResult<()> {
    crate::autostart::set(&app, enabled)
        .map_err(|e| CmdError::new("error", crate::tr!("err.autostart", error = e)))
}

// ───────────── 驗證互動 ─────────────

#[tauri::command]
pub fn get_prompt(core: Core_, id: String) -> Option<Prompt> {
    core.askpass.get().and_then(|a| a.get(&id))
}

#[tauri::command]
pub fn answer_prompt(core: Core_, id: String, value: Option<String>) -> bool {
    core.askpass.get().is_some_and(|a| a.answer(&id, value))
}

// ───────────── 視窗 ─────────────

#[tauri::command]
pub fn show_main(app: AppHandle) {
    crate::windows::show_main(&app);
}

#[tauri::command]
pub fn hide_panel(app: AppHandle) {
    crate::windows::hide_panel(&app);
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    crate::quit(&app);
}
