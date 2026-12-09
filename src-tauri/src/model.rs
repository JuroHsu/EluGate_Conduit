//! 設定模型與 App 設定檔儲存。

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// 第 2 版：一個通道可包含多組本機轉發（`forwards`），共用同一條 SSH 連線
pub const CONFIG_VERSION: u32 = 2;

/// 單一本機轉發：`bind_address:local_port` → `dest_host:dest_port`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct Forward {
    pub bind_address: String,
    pub local_port: u16,
    pub dest_host: String,
    pub dest_port: u16,
}

impl Forward {
    pub fn local_endpoint(&self) -> String {
        format!("{}:{}", bracket(&self.bind_address), self.local_port)
    }

    pub fn destination(&self) -> String {
        format!("{}:{}", bracket(&self.dest_host), self.dest_port)
    }

    pub fn spec(&self) -> String {
        format!("{}:{}", self.local_endpoint(), self.destination())
    }

    /// 用於檢查本機入口的位址：萬用位址改連 loopback
    pub fn probe_address(&self) -> String {
        match normalize_bind(&self.bind_address).as_str() {
            "0.0.0.0" => "127.0.0.1".into(),
            "::" => "::1".into(),
            other => other.to_string(),
        }
    }

    fn key(&self) -> (String, u16, String, u16) {
        (normalize_bind(&self.bind_address), self.local_port, self.dest_host.clone(), self.dest_port)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Tunnel {
    pub id: String,
    pub name: String,
    pub ssh_host: String,
    /// 空值代表使用者預設的 `~/.ssh/config`
    #[serde(default)]
    pub ssh_config_file: Option<String>,
    /// 透過同一條 SSH 連線建立的所有本機轉發（每組對應一個 `-L`）
    #[serde(default)]
    pub forwards: Vec<Forward>,
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
    #[serde(default)]
    pub connect_on_launch: bool,
}

fn default_true() -> bool {
    true
}

pub type ConnectionKey = (String, Option<String>, Vec<(String, u16, String, u16)>);

impl Tunnel {
    /// 影響連線行為的欄位；名稱與啟動選項變更不需要重新連接
    pub fn connection_key(&self) -> ConnectionKey {
        (
            self.ssh_host.clone(),
            self.ssh_config_file.clone().filter(|s| !s.trim().is_empty()),
            self.forwards.iter().map(Forward::key).collect(),
        )
    }

    /// 所有本機入口，以逗號分隔（用於日誌與訊息）
    pub fn local_endpoints(&self) -> String {
        self.forwards.iter().map(Forward::local_endpoint).collect::<Vec<_>>().join(", ")
    }
}

fn bracket(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

pub fn normalize_bind(addr: &str) -> String {
    let a = addr.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    match a.as_str() {
        "" | "*" => "0.0.0.0".into(),
        "localhost" => "127.0.0.1".into(),
        _ => a,
    }
}

/// 兩個監聽位址是否可能互相衝突（萬用位址與任何同族位址重疊）
pub fn binds_overlap(a: &Forward, b: &Forward) -> bool {
    if a.local_port != b.local_port {
        return false;
    }
    let (x, y) = (normalize_bind(&a.bind_address), normalize_bind(&b.bind_address));
    if x == y {
        return true;
    }
    let wild = |s: &str| s == "0.0.0.0" || s == "::";
    let v6 = |s: &str| s.contains(':');
    // "::" 在多數系統為雙堆疊，也會占用 IPv4
    (x == "::" || y == "::") || (wild(&x) && !v6(&y)) || (wild(&y) && !v6(&x))
}

/// `b` 中與 `a` 任一轉發衝突的本機入口
pub fn overlapping_endpoints(a: &Tunnel, b: &Tunnel) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for fb in &b.forwards {
        if a.forwards.iter().any(|fa| binds_overlap(fa, fb)) {
            let e = fb.local_endpoint();
            if !out.contains(&e) {
                out.push(e);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    /// 指定 ssh 執行檔；空值時自動尋找
    #[serde(default)]
    pub ssh_path: Option<String>,
    /// SSH 主機頁預設開啟的設定檔
    #[serde(default)]
    pub ssh_config_path: Option<String>,
    /// 介面語系；空值或 "auto" 時跟隨系統
    #[serde(default)]
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub version: u32,
    #[serde(default)]
    pub tunnels: Vec<Tunnel>,
    #[serde(default)]
    pub prefs: Prefs,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self { version: CONFIG_VERSION, tunnels: vec![], prefs: Prefs::default() }
    }
}

pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(data_dir: &Path) -> Self {
        Self { path: data_dir.join("config.json") }
    }

    fn backup_path(&self) -> PathBuf {
        self.path.with_extension("json.bak")
    }

    fn parse(path: &Path) -> Option<Result<AppConfig>> {
        let text = std::fs::read_to_string(path).ok()?;
        Some(serde_json::from_str::<serde_json::Value>(&text).map_err(anyhow::Error::from).and_then(migrate))
    }

    /// 讀取設定；檔案損毀時另存備份，改用上一份正常的設定（沒有則用預設值）並回傳警告
    pub fn load(&self) -> (AppConfig, Option<String>) {
        let e = match Self::parse(&self.path) {
            None => return (AppConfig::default(), None),
            Some(Ok(cfg)) => return (cfg, None),
            Some(Err(e)) => e,
        };
        let broken = self.path.with_extension(format!(
            "broken-{}.json",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        ));
        let _ = std::fs::copy(&self.path, &broken);
        if let Some(Ok(cfg)) = Self::parse(&self.backup_path()) {
            return (cfg, Some(crate::tr!("config.restoredFromBackup", error = e, path = broken.display())));
        }
        (AppConfig::default(), Some(crate::tr!("config.loadFailed", error = e, path = broken.display())))
    }

    pub fn save(&self, cfg: &AppConfig) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        {
            use std::io::Write;
            // 確實寫入磁碟後才替換，避免斷電時留下空檔或半個檔案
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(cfg)?)?;
            f.sync_all()?;
        }
        // 保留上一份可正常讀取的設定，供主檔損毀時復原
        if matches!(Self::parse(&self.path), Some(Ok(_))) {
            let _ = std::fs::copy(&self.path, self.backup_path());
        }
        std::fs::rename(&tmp, &self.path).with_context(|| crate::tr!("config.saveFailed"))?;
        #[cfg(unix)]
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
        }
        Ok(())
    }
}

/// 設定版本遷移
fn migrate(mut v: serde_json::Value) -> Result<AppConfig> {
    let version = v.get("version").and_then(|x| x.as_u64()).unwrap_or(1) as u32;
    if version > CONFIG_VERSION {
        anyhow::bail!(crate::tr!("config.versionTooNew", version = version));
    }
    if let Some(tunnels) = v.get_mut("tunnels").and_then(|t| t.as_array_mut()) {
        for t in tunnels {
            migrate_tunnel(t);
        }
    }
    v["version"] = CONFIG_VERSION.into();
    Ok(serde_json::from_value(v)?)
}

/// 匯出通道清單：與設定檔相同格式（不含偏好設定；密碼存在系統認證儲存區，不會匯出）
pub fn export_tunnels(tunnels: &[Tunnel]) -> Result<String> {
    Ok(serde_json::to_string_pretty(&serde_json::json!({ "version": CONFIG_VERSION, "tunnels": tunnels }))?)
}

/// 讀取匯出檔或完整設定檔中的通道清單，舊版格式會先遷移
pub fn parse_tunnels(text: &str) -> Result<Vec<Tunnel>> {
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
    if !v.get("tunnels").is_some_and(|t| t.is_array()) {
        anyhow::bail!(crate::tr!("import.noTunnels"));
    }
    Ok(migrate(v)?.tunnels)
}

/// 第 1 版的單一轉發欄位（bindAddress／localPort／destHost／destPort）移入 `forwards`
fn migrate_tunnel(t: &mut serde_json::Value) {
    let Some(obj) = t.as_object_mut() else { return };
    let legacy = ["bindAddress", "localPort", "destHost", "destPort"];
    let fields: Vec<_> = legacy.iter().map(|k| obj.remove(*k)).collect();
    if obj.get("forwards").is_some_and(|f| f.is_array()) {
        return;
    }
    let mut forwards = vec![];
    if fields.iter().any(Option::is_some) {
        let mut f = serde_json::Map::new();
        for (k, val) in legacy.iter().zip(fields) {
            f.insert((*k).into(), val.unwrap_or(serde_json::Value::Null));
        }
        if f["bindAddress"].is_null() {
            f.insert("bindAddress".into(), "127.0.0.1".into());
        }
        forwards.push(serde_json::Value::Object(f));
    }
    obj.insert("forwards".into(), forwards.into());
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Validation {
    pub errors: BTreeMap<String, String>,
    pub warnings: Vec<String>,
}

fn safe_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-:[]%@".contains(c))
}

pub fn validate(t: &Tunnel, others: &[Tunnel]) -> Validation {
    let mut v = Validation::default();
    let mut err = |k: String, msg: String| {
        v.errors.entry(k).or_insert(msg);
    };
    if t.name.trim().is_empty() {
        err("name".into(), crate::tr!("valid.nameRequired"));
    }
    if t.ssh_host.trim().is_empty() {
        err("sshHost".into(), crate::tr!("valid.hostRequired"));
    } else if !safe_token(t.ssh_host.trim()) {
        err("sshHost".into(), crate::tr!("valid.hostInvalid"));
    }
    if let Some(f) = &t.ssh_config_file {
        if !f.trim().is_empty() && !Path::new(f.trim()).exists() {
            err("sshConfigFile".into(), crate::tr!("valid.configMissing"));
        }
    }
    if t.forwards.is_empty() {
        err("forwards".into(), crate::tr!("valid.forwardRequired"));
    }

    let mut public = false;
    let mut privileged = false;
    for (i, f) in t.forwards.iter().enumerate() {
        let k = |field: &str| format!("forwards.{i}.{field}");
        let bind = f.bind_address.trim();
        if !(bind == "localhost" || bind == "*" || bind.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()) {
            err(k("bindAddress"), crate::tr!("valid.bindInvalid"));
        }
        if f.local_port == 0 {
            err(k("localPort"), crate::tr!("valid.portRange"));
        }
        if f.dest_port == 0 {
            err(k("destPort"), crate::tr!("valid.portRange"));
        }
        if f.dest_host.trim().is_empty() {
            err(k("destHost"), crate::tr!("valid.destRequired"));
        } else if !safe_token(f.dest_host.trim()) {
            err(k("destHost"), crate::tr!("valid.destInvalid"));
        }
        // 同一通道內的本機入口不可重複，否則 ssh 會因 ExitOnForwardFailure 直接結束
        if f.local_port != 0 {
            if let Some(prev) = t.forwards[..i].iter().find(|p| binds_overlap(p, f)) {
                err(k("localPort"), crate::tr!("valid.duplicateLocal", endpoint = prev.local_endpoint()));
            }
        }
        let n = normalize_bind(bind);
        public |= n != "127.0.0.1" && n != "::1";
        privileged |= f.local_port != 0 && f.local_port < 1024;
    }

    if public {
        v.warnings.push(crate::tr!("warn.notLoopback"));
    }
    if privileged && !cfg!(windows) {
        v.warnings.push(crate::tr!("warn.privilegedPort"));
    }
    for o in others.iter().filter(|o| o.id != t.id) {
        for endpoint in overlapping_endpoints(t, o) {
            v.warnings.push(crate::tr!("warn.sameEndpoint", name = o.name, endpoint = endpoint));
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(bind: &str, port: u16) -> Forward {
        Forward { bind_address: bind.into(), local_port: port, dest_host: "127.0.0.1".into(), dest_port: 80 }
    }

    fn t(bind: &str, port: u16) -> Tunnel {
        Tunnel {
            id: bind.into(),
            name: bind.into(),
            ssh_host: "h".into(),
            ssh_config_file: None,
            forwards: vec![f(bind, port)],
            auto_reconnect: true,
            connect_on_launch: false,
        }
    }

    #[test]
    fn bind_overlap_considers_address_scope() {
        assert!(binds_overlap(&f("127.0.0.1", 16000), &f("localhost", 16000)));
        assert!(binds_overlap(&f("0.0.0.0", 16000), &f("127.0.0.1", 16000)));
        assert!(binds_overlap(&f("::", 16000), &f("127.0.0.1", 16000)));
        assert!(!binds_overlap(&f("127.0.0.1", 16000), &f("127.0.0.2", 16000)));
        assert!(!binds_overlap(&f("127.0.0.1", 16000), &f("127.0.0.1", 16001)));
        assert!(!binds_overlap(&f("0.0.0.0", 16000), &f("::1", 16000)));
    }

    #[test]
    fn restores_last_good_config_when_main_file_is_broken() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut cfg = AppConfig::default();
        cfg.tunnels.push(t("127.0.0.1", 16000));
        store.save(&cfg).unwrap();
        store.save(&cfg).unwrap();
        std::fs::write(dir.path().join("config.json"), "").unwrap();
        let (loaded, warning) = store.load();
        assert_eq!(loaded.tunnels.len(), 1);
        assert!(warning.is_some());
    }

    #[test]
    fn export_round_trips_and_accepts_v1_files() {
        let list = vec![t("127.0.0.1", 16000)];
        let back = parse_tunnels(&export_tunnels(&list).unwrap()).unwrap();
        assert_eq!(back, list);
        let v1 = r#"{"version":1,"tunnels":[{"id":"a","name":"db","sshHost":"h","bindAddress":"127.0.0.1","localPort":1433,"destHost":"127.0.0.1","destPort":1433}]}"#;
        let old = parse_tunnels(v1).unwrap();
        assert_eq!(old[0].forwards[0].local_port, 1433);
        assert!(parse_tunnels("{}").is_err());
    }

    #[test]
    fn rejects_option_injection() {
        let mut x = t("127.0.0.1", 16000);
        x.ssh_host = "-oProxyCommand=calc".into();
        assert!(validate(&x, &[]).errors.contains_key("sshHost"));
        x.forwards[0].dest_host = "-oProxyCommand=calc".into();
        assert!(validate(&x, &[]).errors.contains_key("forwards.0.destHost"));
    }

    #[test]
    fn rejects_duplicate_local_ports_in_one_tunnel() {
        let mut x = t("127.0.0.1", 1433);
        x.forwards.push(f("127.0.0.1", 3389));
        assert!(validate(&x, &[]).errors.is_empty());
        x.forwards.push(f("localhost", 1433));
        assert!(validate(&x, &[]).errors.contains_key("forwards.2.localPort"));
        x.forwards.clear();
        assert!(validate(&x, &[]).errors.contains_key("forwards"));
    }

    #[test]
    fn detects_conflicts_between_tunnels() {
        let mut a = t("127.0.0.1", 1433);
        a.forwards.push(f("127.0.0.1", 3389));
        let mut b = t("0.0.0.0", 3389);
        b.id = "b".into();
        assert_eq!(overlapping_endpoints(&a, &b), vec!["0.0.0.0:3389".to_string()]);
        assert_eq!(validate(&a, &[b]).warnings.len(), 1);
    }

    #[test]
    fn migrates_single_forward_configs() {
        let v1 = serde_json::json!({
            "version": 1,
            "tunnels": [{
                "id": "x", "name": "DB", "sshHost": "h", "bindAddress": "127.0.0.1",
                "localPort": 1433, "destHost": "10.0.0.5", "destPort": 1433,
                "autoReconnect": false, "connectOnLaunch": true
            }]
        });
        let cfg = migrate(v1).unwrap();
        assert_eq!(cfg.version, CONFIG_VERSION);
        let t = &cfg.tunnels[0];
        assert_eq!(t.forwards, vec![Forward {
            bind_address: "127.0.0.1".into(), local_port: 1433, dest_host: "10.0.0.5".into(), dest_port: 1433
        }]);
        assert!(!t.auto_reconnect && t.connect_on_launch);
        // 已是新格式時保持不變
        let again = migrate(serde_json::to_value(&cfg).unwrap()).unwrap();
        assert_eq!(again.tunnels, cfg.tunnels);
    }
}
