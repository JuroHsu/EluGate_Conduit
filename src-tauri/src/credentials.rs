//! SSH 主機密碼：使用者選擇記住時，存放在作業系統的認證儲存區
//! （Windows 認證管理員、macOS 鑰匙圈、Linux Secret Service），不寫入任何設定檔或日誌。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const SERVICE: &str = "EluGate Conduit";

/// 連同密碼一起保存登入目標，只在 ssh 詢問的正是這個帳號與主機時自動回答，
/// 避免把密碼送給 ProxyJump 跳板機或其他主機。
#[derive(Serialize, Deserialize)]
pub struct SavedLogin {
    pub user: String,
    pub host: String,
    pub password: String,
}

impl SavedLogin {
    /// OpenSSH 的密碼提示格式為 `user@host's password:`
    pub fn matches_prompt(&self, prompt: &str) -> bool {
        let expected = format!("{}@{}'s password", self.user, self.host).to_lowercase();
        prompt.to_lowercase().contains(&expected)
    }
}

fn entry(alias: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, &format!("ssh-host:{alias}")).context(crate::tr!("err.credential", error = "entry"))
}

fn wrap(e: keyring::Error) -> anyhow::Error {
    anyhow::anyhow!(crate::tr!("err.credential", error = e))
}

pub fn save(alias: &str, login: &SavedLogin) -> Result<()> {
    entry(alias)?.set_password(&serde_json::to_string(login)?).map_err(wrap)
}

pub fn load(alias: &str) -> Result<Option<SavedLogin>> {
    match entry(alias)?.get_password() {
        Ok(json) => Ok(serde_json::from_str(&json).ok()),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(wrap(e)),
    }
}

pub fn delete(alias: &str) -> Result<bool> {
    match entry(alias)?.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(e) => Err(wrap(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_the_saved_target() {
        let login = SavedLogin { user: "user".into(), host: "192.0.2.10".into(), password: "x".into() };
        assert!(login.matches_prompt("user@192.0.2.10's password: "));
        assert!(!login.matches_prompt("user@jump.example.com's password: "));
        assert!(!login.matches_prompt("Enter passphrase for key 'id_ed25519':"));
    }

    /// 會寫入真實的系統認證儲存區，因此預設不執行：cargo test -- --ignored credential_store
    #[test]
    #[ignore]
    fn credential_store_round_trip() {
        let alias = format!("conduit-test-{}", uuid::Uuid::new_v4().simple());
        let login = SavedLogin { user: "tester".into(), host: "127.0.0.1".into(), password: "p@ss word".into() };
        save(&alias, &login).unwrap();
        let back = load(&alias).unwrap().unwrap();
        assert_eq!((back.user.as_str(), back.host.as_str(), back.password.as_str()), ("tester", "127.0.0.1", "p@ss word"));
        assert!(delete(&alias).unwrap());
        assert!(load(&alias).unwrap().is_none());
        assert!(!delete(&alias).unwrap());
    }
}
