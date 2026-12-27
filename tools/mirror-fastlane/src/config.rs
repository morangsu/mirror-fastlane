use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

use crate::platform;

fn default_gopeed_url() -> String { "http://127.0.0.1:9999".into() }
fn default_port() -> u16 { 19317 }
fn default_direct_mode() -> bool { true }
fn default_true() -> bool { true }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_gopeed_url")]
    pub gopeed_api_url: String,
    /// Gopeed API 令牌：明文或 "dpapi:<base64>"（与 auth.txt 同格式）
    #[serde(default)]
    pub api_token: String,
    /// 扩展 ↔ 本机服务的共享密钥（安装脚本生成，扩展设置页填入）
    #[serde(default)]
    pub client_secret: String,
    #[serde(default = "default_direct_mode")]
    pub direct_mode: bool,
    #[serde(default)]
    pub download_dir: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Gopeed 主程序路径；为空时从 gopeed: 协议注册表 / 常见安装位置自动发现
    #[serde(default)]
    pub gopeed_path: String,
    /// 点击下载时若 Gopeed API 不在线，是否自动以 --hidden 拉起 Gopeed
    #[serde(default = "default_true")]
    pub gopeed_auto_launch: bool,
    /// 本服务拉起的 Gopeed，在全部任务结束且无进行中的调度时是否自动结束进程
    #[serde(default = "default_true")]
    pub gopeed_auto_exit: bool,
    /// 双击/手动运行 exe 时是否用 toast 提示「已启动 / 已在运行」
    #[serde(default = "default_true")]
    pub startup_toast: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gopeed_api_url: default_gopeed_url(),
            api_token: String::new(),
            client_secret: String::new(),
            direct_mode: default_direct_mode(),
            download_dir: String::new(),
            port: default_port(),
            gopeed_path: String::new(),
            gopeed_auto_launch: default_true(),
            gopeed_auto_exit: default_true(),
            startup_toast: default_true(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(self).unwrap_or_default()))?;
        fs::rename(&tmp, path)
    }

    pub fn resolved_api_token(&self) -> String {
        let t = self.api_token.trim();
        if let Some(b64) = t.strip_prefix("dpapi:") {
            platform::dpapi_unprotect(b64.trim()).unwrap_or_default()
        } else {
            t.to_string()
        }
    }

    pub fn token_configured(&self) -> bool {
        let t = self.resolved_api_token();
        t.len() >= 8 && t.len() <= 512 && !t.chars().any(|c| c.is_whitespace())
    }

    pub fn secret_configured(&self) -> bool {
        self.client_secret.trim().len() >= 16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe() {
        let c = Config::default();
        assert_eq!(c.gopeed_api_url, "http://127.0.0.1:9999");
        assert_eq!(c.port, 19317);
        assert!(c.direct_mode);
        assert!(c.gopeed_auto_launch);
        assert!(c.gopeed_auto_exit);
        assert!(c.startup_toast);
        assert!(c.gopeed_path.is_empty());
        assert!(!c.token_configured());
        assert!(!c.secret_configured());
    }

    #[test]
    fn old_config_gets_manage_defaults() {
        let c: Config = serde_json::from_str(r#"{"gopeed_api_url":"http://127.0.0.1:9999","api_token":"x","direct_mode":true}"#).unwrap();
        assert!(c.gopeed_auto_launch);
        assert!(c.gopeed_auto_exit);
        assert!(c.startup_toast);
        assert!(c.gopeed_path.is_empty());
        let off: Config = serde_json::from_str(r#"{"gopeed_auto_launch":false,"gopeed_auto_exit":false,"startup_toast":false}"#).unwrap();
        assert!(!off.gopeed_auto_launch);
        assert!(!off.gopeed_auto_exit);
        assert!(!off.startup_toast);
    }

    #[test]
    fn load_save_roundtrip() {
        let p = std::env::temp_dir().join("mfl_cfg_test.json");
        let mut c = Config::default();
        c.api_token = "secret-token-123".into();
        c.client_secret = "a".repeat(32);
        c.direct_mode = true;
        c.save(&p).unwrap();
        let c2 = Config::load(&p);
        assert_eq!(c2.api_token, "secret-token-123");
        assert_eq!(c2.client_secret, "a".repeat(32));
        assert!(c2.direct_mode);
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn dpapi_roundtrip() {
        let plain = "mfl-live-token-0123456789abcdef";
        let enc = platform::dpapi_protect(plain).unwrap();
        assert!(enc.len() > 32);
        let mut c = Config::default();
        c.api_token = format!("dpapi:{}", enc);
        assert_eq!(c.resolved_api_token(), plain);
        assert!(c.token_configured());
    }
}
