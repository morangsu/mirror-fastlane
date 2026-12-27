//! 自动配置 Gopeed：确保 Gopeed 的 TCP API 开启、令牌与 config.json 一致、
//! Webhook 指向本机服务、关闭会干扰直连的 GitHub 镜像与脚本执行，并对齐下载目录。
//!
//! Gopeed 2.0 把配置以 JSON 存在 `storage/gopeed.db`（bbolt）的 `config` 桶
//! `config` 键中。Gopeed 未运行时直接离线改写（先备份 .mfl.bak，再临时文件替换）；
//! 正在运行时绝不强杀（可能有下载任务），留给服务后台在 Gopeed 退出后自动补写。

use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::bolt;
use crate::config::Config;
use crate::gopeed::{any_gopeed_process, resolve_gopeed_exe};
use crate::log;

static SYNC_LOCK: Mutex<()> = Mutex::new(());
static DIRTY_GEN: AtomicU64 = AtomicU64::new(1);

/// 配置发生变化（/config 保存等）后递增代数，让服务后台重新同步一次。
pub fn mark_dirty() {
    DIRTY_GEN.fetch_add(1, Ordering::SeqCst);
}

pub fn dirty_generation() -> u64 {
    DIRTY_GEN.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    /// configured / already / deferred-running / not-found / no-db / failed
    pub status: String,
    pub db_path: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
}

impl SyncReport {
    fn new(status: &str, db_path: Option<&Path>, message: impl Into<String>) -> Self {
        Self {
            status: status.to_string(),
            db_path: db_path.map(|p| p.to_string_lossy().to_string()),
            message: message.into(),
            changed: Vec::new(),
        }
    }

    pub fn ok(&self) -> bool {
        matches!(self.status.as_str(), "configured" | "already")
    }
}

/// 解析 `http://127.0.0.1:9999` 这类本机地址为 Gopeed 监听用的 `127.0.0.1:9999`。
pub fn gopeed_listen_address(api_url: &str) -> Option<String> {
    let s = api_url.trim();
    let rest = s.strip_prefix("http://")?;
    let hostport = rest.split('/').next().unwrap_or("");
    let (host, port) = hostport.rsplit_once(':')?;
    let host_ok = matches!(host.to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost");
    let port: u16 = port.parse().ok()?;
    if !host_ok || port == 0 { return None; }
    Some(format!("127.0.0.1:{}", port))
}

/// 在已解析的 Gopeed 配置 JSON 上应用本工具的集成要求。
/// 返回发生变化的字段名（不含任何令牌值），空表示已符合要求。
pub fn apply_config_patch(value: &mut Value, cfg: &Config, token: &str, webhook_url: &str) -> Result<Vec<String>, String> {
    let obj = value.as_object_mut().ok_or_else(|| "Gopeed 配置不是 JSON 对象".to_string())?;
    let mut changed = Vec::new();

    // api：开启 TCP API，地址与 config.json 对齐，令牌与 config.json 一致
    let api = obj
        .entry("api".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let api = api.as_object_mut().ok_or_else(|| "Gopeed api 配置格式异常".to_string())?;
    if api.get("enable").and_then(|v| v.as_bool()) != Some(true) {
        api.insert("enable".into(), Value::Bool(true));
        changed.push("api.enable".into());
    }
    if api.get("network").and_then(|v| v.as_str()) != Some("tcp") {
        api.insert("network".into(), Value::String("tcp".into()));
        changed.push("api.network".into());
    }
    if let Some(addr) = gopeed_listen_address(&cfg.gopeed_api_url) {
        if api.get("address").and_then(|v| v.as_str()) != Some(addr.as_str()) {
            api.insert("address".into(), Value::String(addr));
            changed.push("api.address".into());
        }
    }
    if !token.is_empty() && api.get("token").and_then(|v| v.as_str()) != Some(token) {
        api.insert("token".into(), Value::String(token.to_string()));
        changed.push("api.token".into());
    }
    if !api.contains_key("mcpEnable") {
        api.insert("mcpEnable".into(), Value::Bool(false));
    }

    // webhook：指向本机服务，保留用户已有的其他 Webhook 地址
    let wh = obj
        .entry("webhook".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let wh = wh.as_object_mut().ok_or_else(|| "Gopeed webhook 配置格式异常".to_string())?;
    if wh.get("enable").and_then(|v| v.as_bool()) != Some(true) {
        wh.insert("enable".into(), Value::Bool(true));
        changed.push("webhook.enable".into());
    }
    let urls = wh
        .entry("urls".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !urls.is_array() {
        *urls = Value::Array(Vec::new());
    }
    if let Some(arr) = urls.as_array_mut() {
        let present = arr.iter().any(|u| u.as_str() == Some(webhook_url));
        if !present {
            arr.push(Value::String(webhook_url.to_string()));
            changed.push("webhook.urls".into());
        }
    }

    // 关闭 Gopeed 自带的 GitHub 镜像改写，避免与扩展直连调度重复改写 URL
    if let Some(gm) = obj.get_mut("githubMirror").and_then(|v| v.as_object_mut()) {
        if gm.get("enabled").and_then(|v| v.as_bool()) != Some(false) {
            gm.insert("enabled".into(), Value::Bool(false));
            changed.push("githubMirror.enabled".into());
        }
    }

    // 关闭脚本执行（旧版安装器曾用它转发 webhook，现在由本机服务直接接收）
    if let Some(sc) = obj.get_mut("script").and_then(|v| v.as_object_mut()) {
        if sc.get("enable").and_then(|v| v.as_bool()) != Some(false) {
            sc.insert("enable".into(), Value::Bool(false));
            changed.push("script.enable".into());
        }
    }

    // 下载目录对齐（config.json 留空时不覆盖 Gopeed 原设置）
    let dir = cfg.download_dir.trim();
    if !dir.is_empty() && obj.get("downloadDir").and_then(|v| v.as_str()) != Some(dir) {
        obj.insert("downloadDir".into(), Value::String(dir.to_string()));
        changed.push("downloadDir".into());
    }

    Ok(changed)
}

fn locate_db(exe: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = exe.parent() {
        candidates.push(dir.join("storage").join("gopeed.db"));
        candidates.push(dir.join("gopeed.db"));
        if let Some(parent) = dir.parent() {
            // scoop 的 current -> 版本号 目录：兼容旧布局
            candidates.push(parent.join("storage").join("gopeed.db"));
        }
    }
    for var in ["APPDATA", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var).map(PathBuf::from) {
            candidates.push(base.join("Gopeed").join("storage").join("gopeed.db"));
            candidates.push(base.join("Gopeed").join("gopeed.db"));
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        candidates.push(home.join(".gopeed").join("storage").join("gopeed.db"));
        candidates.push(home.join("Gopeed").join("storage").join("gopeed.db"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// 读取数据库里的 config JSON 字符串。
fn read_config_json(db_path: &Path) -> Result<(bolt::Database, String), String> {
    let db = bolt::read_db(db_path)?;
    let raw = db
        .root
        .get_bucket(b"config")
        .and_then(|b| b.get(b"config"))
        .ok_or_else(|| "Gopeed 数据库缺少 config 桶/键".to_string())?;
    let text = String::from_utf8(raw.to_vec()).map_err(|_| "Gopeed 配置不是 UTF-8".to_string())?;
    Ok((db, text))
}

fn backup_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".mfl.bak");
    PathBuf::from(name)
}

fn tmp_path(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".mfl.tmp");
    PathBuf::from(name)
}

/// 离线写入 Gopeed 配置。调用前必须确认 Gopeed 未运行。
fn write_config_offline(
    db_path: &Path,
    cfg: &Config,
    token: &str,
    webhook_url: &str,
    log_file: &Path,
) -> SyncReport {
    let (mut db, raw) = match read_config_json(db_path) {
        Ok(v) => v,
        Err(e) => {
            log(log_file, &format!("GOPEED 读取配置失败 {}: {}", db_path.display(), e));
            return SyncReport::new("failed", Some(db_path), format!("读取 Gopeed 配置失败：{}", e));
        }
    };
    let mut value: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            log(log_file, &format!("GOPEED 配置 JSON 解析失败: {}", e));
            return SyncReport::new("failed", Some(db_path), format!("Gopeed 配置 JSON 无法解析：{}", e));
        }
    };
    let changed = match apply_config_patch(&mut value, cfg, token, webhook_url) {
        Ok(c) => c,
        Err(e) => {
            log(log_file, &format!("GOPEED 配置未修改: {}", e));
            return SyncReport::new("failed", Some(db_path), e);
        }
    };
    if changed.is_empty() {
        return SyncReport::new("already", Some(db_path), "Gopeed 配置已符合要求");
    }
    let new_text = match serde_json::to_string(&value) {
        Ok(t) => t,
        Err(e) => return SyncReport::new("failed", Some(db_path), format!("序列化 Gopeed 配置失败：{}", e)),
    };
    if let Some(bucket) = db.root.get_bucket_mut(b"config") {
        bucket.put(b"config", new_text.into_bytes());
    }
    let bytes = match bolt::write_db_bytes(&db) {
        Ok(b) => b,
        Err(e) => {
            log(log_file, &format!("GOPEED 重建数据库失败: {}", e));
            return SyncReport::new("failed", Some(db_path), format!("重建 Gopeed 数据库失败：{}", e));
        }
    };
    let bak = backup_path(db_path);
    if let Err(e) = std::fs::copy(db_path, &bak) {
        log(log_file, &format!("GOPEED 备份失败 {}: {}", bak.display(), e));
        return SyncReport::new("failed", Some(db_path), format!("备份 Gopeed 数据库失败：{}", e));
    }
    let tmp = tmp_path(db_path);
    {
        use std::io::Write;
        let write_res = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(&bytes)?;
                f.sync_all()
            });
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            log(log_file, &format!("GOPEED 写入临时库失败: {}", e));
            return SyncReport::new("failed", Some(db_path), format!("写入临时数据库失败：{}", e));
        }
    }
    if let Err(e) = std::fs::rename(&tmp, db_path) {
        let _ = std::fs::remove_file(&tmp);
        log(log_file, &format!("GOPEED 替换数据库失败: {}", e));
        return SyncReport::new("failed", Some(db_path), format!("替换 Gopeed 数据库失败：{}", e));
    }
    // 回读校验：确认新库能被解析且配置字段已经达到目标
    let verify_ok = match read_config_json(db_path) {
        Ok((_, text)) => match serde_json::from_str::<Value>(&text) {
            Ok(mut v) => apply_config_patch(&mut v, cfg, token, webhook_url)
                .map(|c| c.is_empty())
                .unwrap_or(false),
            Err(_) => false,
        },
        Err(_) => false,
    };
    if !verify_ok {
        let _ = std::fs::copy(&bak, db_path);
        log(log_file, "GOPEED 写入回读校验失败，已从备份恢复原数据库");
        return SyncReport::new("failed", Some(db_path), "回读校验失败，已恢复原数据库");
    }
    log(
        log_file,
        &format!(
            "GOPEED config 已自动更新 db={} fields={} (token 已同步，不记录明文)",
            db_path.display(),
            changed.join(",")
        ),
    );
    let mut rep = SyncReport::new("configured", Some(db_path), "已写入 Gopeed 配置");
    rep.changed = changed;
    rep
}

/// 尝试把当前 config.json 的集成设置写入 Gopeed。
/// 返回报告；任何失败都不应阻断安装流程。
pub fn ensure_configured(cfg: &Config, log_file: &Path) -> SyncReport {
    let _guard = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(exe) = resolve_gopeed_exe(&cfg.gopeed_path) else {
        return SyncReport::new("not-found", None, "未找到 gopeed.exe");
    };
    let Some(db_path) = locate_db(&exe) else {
        return SyncReport::new("no-db", None, "尚未找到 Gopeed 数据库（Gopeed 可能尚未启动过）");
    };
    let token = cfg.resolved_api_token();
    if token.len() < 8 {
        return SyncReport::new("failed", Some(&db_path), "Gopeed API 令牌未配置");
    }
    if any_gopeed_process() {
        log(
            log_file,
            &format!("GOPEED config 待同步：检测到 gopeed.exe 正在运行，待其退出后由服务自动补写 db={}", db_path.display()),
        );
        return SyncReport::new(
            "deferred-running",
            Some(&db_path),
            "Gopeed 正在运行；退出 Gopeed 后本机服务会自动完成配置",
        );
    }
    let webhook_url = format!("http://127.0.0.1:{}", if cfg.port == 0 { 19317 } else { cfg.port });
    write_config_offline(&db_path, cfg, &token, &webhook_url, log_file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_cfg() -> Config {
        Config {
            gopeed_api_url: "http://127.0.0.1:9999".into(),
            api_token: "token-0123456789abcdef".into(),
            port: 19317,
            download_dir: r"E:\Downloads".into(),
            gopeed_path: String::new(),
            ..Config::default()
        }
    }

    #[test]
    fn listen_address_parses_only_local_http() {
        assert_eq!(gopeed_listen_address("http://127.0.0.1:9999"), Some("127.0.0.1:9999".into()));
        assert_eq!(gopeed_listen_address("http://localhost:1234/"), Some("127.0.0.1:1234".into()));
        assert_eq!(gopeed_listen_address("http://10.0.0.1:9999"), None);
        assert_eq!(gopeed_listen_address("https://127.0.0.1:9999"), None);
    }

    #[test]
    fn patch_enables_api_webhook_and_disables_interference() {
        let cfg = test_cfg();
        let mut v = json!({
            "downloadDir": "D:\\old",
            "api": {"enable": false, "mcpEnable": false, "network": "unix", "address": "x", "token": "old"},
            "webhook": {"enable": false, "urls": ["https://keep.example/hook"]},
            "githubMirror": {"enabled": true},
            "script": {"enable": true, "paths": ["x.ps1"]}
        });
        let changed = apply_config_patch(&mut v, &cfg, "token-0123456789abcdef", "http://127.0.0.1:19317").unwrap();
        assert!(changed.contains(&"api.enable".into()));
        assert!(changed.contains(&"api.network".into()));
        assert!(changed.contains(&"api.token".into()));
        assert_eq!(v["api"]["enable"], json!(true));
        assert_eq!(v["api"]["network"], json!("tcp"));
        assert_eq!(v["api"]["address"], json!("127.0.0.1:9999"));
        assert_eq!(v["api"]["token"], json!("token-0123456789abcdef"));
        assert_eq!(v["webhook"]["enable"], json!(true));
        assert_eq!(v["webhook"]["urls"], json!(["https://keep.example/hook", "http://127.0.0.1:19317"]));
        assert_eq!(v["githubMirror"]["enabled"], json!(false));
        assert_eq!(v["script"]["enable"], json!(false));
        assert_eq!(v["downloadDir"], json!(r"E:\Downloads"));
        let again = apply_config_patch(&mut v, &cfg, "token-0123456789abcdef", "http://127.0.0.1:19317").unwrap();
        assert!(again.is_empty(), "第二次应用应无变化: {:?}", again);
    }

    #[test]
    fn patch_keeps_existing_webhook_and_empty_download_dir() {
        let mut cfg = test_cfg();
        cfg.download_dir = String::new();
        let mut v = json!({"downloadDir": "D:\\keep", "webhook": {"enable": true, "urls": ["http://127.0.0.1:19317"]}});
        let changed = apply_config_patch(&mut v, &cfg, "token-0123456789abcdef", "http://127.0.0.1:19317").unwrap();
        assert!(!changed.iter().any(|c| c == "webhook.urls" || c == "downloadDir"));
        assert_eq!(v["downloadDir"], json!("D:\\keep"));
    }

    #[test]
    fn offline_write_and_reload_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mfl_gopeed_sync_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("gopeed.db");
        let log_path = dir.join("test.log");
        // 构造类似 Gopeed 的 bbolt 数据库
        let mut root = bolt::Bucket::default();
        let mut cb = bolt::Bucket::default();
        cb.put(b"config", json!({
            "downloadDir": "D:\\old",
            "api": {"enable": false, "network": "tcp", "address": "127.0.0.1:9999", "token": ""},
            "webhook": {"enable": false, "urls": []},
            "script": {"enable": true, "paths": ["old.ps1"]},
            "githubMirror": {"enabled": true}
        }).to_string().into_bytes());
        root.entries.insert(b"config".to_vec(), bolt::Node::Bucket(cb));
        root.entries.insert(b"empty".to_vec(), bolt::Node::Bucket(bolt::Bucket::default()));
        let db = bolt::Database { page_size: 4096, txid: 10, root };
        std::fs::write(&db_path, bolt::write_db_bytes(&db).unwrap()).unwrap();

        let cfg = test_cfg();
        let rep = write_config_offline(&db_path, &cfg, "token-0123456789abcdef", "http://127.0.0.1:19317", &log_path);
        assert_eq!(rep.status, "configured", "{:?}", rep);
        assert!(backup_path(&db_path).is_file());
        let (_, text) = read_config_json(&db_path).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["api"]["enable"], json!(true));
        assert_eq!(v["api"]["token"], json!("token-0123456789abcdef"));
        assert_eq!(v["webhook"]["urls"], json!(["http://127.0.0.1:19317"]));
        // 再跑一次应为 already
        let rep2 = write_config_offline(&db_path, &cfg, "token-0123456789abcdef", "http://127.0.0.1:19317", &log_path);
        assert_eq!(rep2.status, "already", "{:?}", rep2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
