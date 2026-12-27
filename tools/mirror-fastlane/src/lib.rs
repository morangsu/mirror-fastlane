pub mod bolt;
pub mod browser_ext;
pub mod config;
pub mod config_gui;
pub mod gopeed;
pub mod gopeed_setup;
pub mod intents;
pub mod setup;
pub mod task;
pub mod toast;
pub mod update;
pub mod verify;
pub mod webhook;
pub mod platform;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const KEEP_DAYS: i64 = 7;
pub const MAX_OUTBOX_LINES: usize = 200;
pub const MAX_RECENT: usize = 50;
pub const MAX_IDS: usize = 200;
pub const TASK_FOLDER: &str = "_mfl-tasks";
/// 服务日志单文件上限（超过就循环轮转）；配合 LOG_BACKUPS 份备份，总占用有上限
pub const LOG_MAX_BYTES: u64 = 512 * 1024;
pub const LOG_BACKUPS: usize = 2;

static LOG_LOCK: Mutex<()> = Mutex::new(());
static OUTBOX_LOCK: Mutex<()> = Mutex::new(());

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn file_mtime_ms(p: &Path) -> i64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn log_backup_path(file: &Path, idx: usize) -> PathBuf {
    let mut name: OsString = file.as_os_str().to_os_string();
    name.push(format!(".{}", idx));
    PathBuf::from(name)
}

/// 超过上限就丢弃最旧备份、依次后移，把当前日志改名为 .1；写入量始终有界
fn rotate_log(file: &Path, backups: usize) {
    if backups == 0 {
        let _ = fs::write(file, b"");
        return;
    }
    for i in (2..=backups).rev() {
        let from = log_backup_path(file, i - 1);
        let to = log_backup_path(file, i);
        if from.is_file() {
            let _ = fs::remove_file(&to);
            let _ = fs::rename(&from, &to);
        }
    }
    let first = log_backup_path(file, 1);
    let _ = fs::remove_file(&first);
    let _ = fs::rename(file, &first);
}

fn append_log_with_limits(file: &Path, line: &str, max_bytes: u64, backups: usize) {
    if max_bytes > 0 {
        if let Ok(meta) = fs::metadata(file) {
            if meta.len() >= max_bytes {
                rotate_log(file, backups);
            }
        }
    }
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
}

pub fn log(file: &Path, msg: &str) {
    let line = format!("[{}] {}\n", now_ms(), msg);
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    append_log_with_limits(file, &line, LOG_MAX_BYTES, LOG_BACKUPS);
    eprintln!("{}", line);
}

pub fn resolve_outbox_path(download_dir: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    download_dir.join(TASK_FOLDER).join("outbox.txt")
}

/// outbox 是 `|` 分隔的单行格式；清洗分隔符与换行，防止外部文件名注入伪造记录。
/// 当前扩展已改为通过 `/result` HTTP 接口拉取结果；保留 outbox 写入以兼容旧版扩展与外部脚本。
pub fn clean_outbox_field(s: &str) -> String {
    s.chars().map(|c| if c == '|' || c == '\r' || c == '\n' { '_' } else { c }).collect()
}

pub fn write_outbox_line(outbox: &Path, file_path: &str, hash: &str, state: &str, trust: &str) -> bool {
    let mut line = format!("{}|{}|{}|{}",
        clean_outbox_field(file_path), clean_outbox_field(hash), clean_outbox_field(state), now_ms());
    if !trust.is_empty() {
        line.push('|');
        line.push_str(&clean_outbox_field(trust));
    }
    if let Some(dir) = outbox.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // 并发校验各自算完哈希后会同时写 outbox；追加与裁剪必须串行，否则会互相覆盖丢记录
    let _guard = OUTBOX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..6 {
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(outbox) {
            if writeln!(f, "{}", line).is_ok() {
                trim_outbox_unlocked(outbox);
                return true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    false
}

fn trim_outbox_unlocked(outbox: &Path) {
    let Ok(text) = fs::read_to_string(outbox) else { return };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let cut = now_ms() - KEEP_DAYS * 86_400_000;
    let mut kept: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| {
            let ts = l.split('|').nth(3).and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
            ts == 0 || ts >= cut
        })
        .collect();
    if kept.len() > MAX_OUTBOX_LINES {
        kept = kept.split_off(kept.len() - MAX_OUTBOX_LINES);
    }
    if kept.len() != lines.len() {
        let _ = fs::write(outbox, format!("{}\n", kept.join("\n")));
    }
}

pub fn trim_outbox(outbox: &Path) {
    let _guard = OUTBOX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    trim_outbox_unlocked(outbox);
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MirrorStat {
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub last_at: i64,
    #[serde(default)]
    pub last_name: String,
    #[serde(default)]
    pub last_url: String,
    #[serde(default)]
    pub last_success_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentEvent {
    pub ts: i64,
    pub event: String,
    pub name: String,
    pub host: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub mirrors: BTreeMap<String, MirrorStat>,
    #[serde(default)]
    pub recent: Vec<RecentEvent>,
    #[serde(default)]
    pub error_ids: Vec<String>,
    #[serde(default)]
    pub done_ids: Vec<String>,
    /// 由本服务拉起、受管自动退出的 Gopeed 进程 PID（0 表示未托管）
    #[serde(default)]
    pub managed_pid: u32,
    #[serde(default)]
    pub managed_since: i64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            updated_at: 0,
            mirrors: BTreeMap::new(),
            recent: Vec::new(),
            error_ids: Vec::new(),
            done_ids: Vec::new(),
            managed_pid: 0,
            managed_since: 0,
        }
    }
}

impl State {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        let tmp = path.with_extension("json.tmp");
        if let Ok(s) = serde_json::to_string_pretty(self) {
            if fs::write(&tmp, format!("{}\n", s)).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }

    pub fn push_recent(&mut self, ev: RecentEvent) {
        self.recent.insert(0, ev);
        self.recent.truncate(MAX_RECENT);
    }

    pub fn push_id(vec: &mut Vec<String>, id: &str) {
        if id.is_empty() { return; }
        if vec.iter().any(|x| x == id) { return; }
        vec.push(id.to_string());
        if vec.len() > MAX_IDS {
            let n = vec.len() - MAX_IDS;
            vec.drain(0..n);
        }
    }
}

/// 编译进 exe 的镜像清单兜底：只放了 exe + 安装脚本、没带 builtin-mirrors.json 时仍能校验白名单
const EMBEDDED_MIRRORS: &str = include_str!("../../../data/builtin-mirrors.json");

/// 编译进 exe 的内置镜像清单原文，首次自举时写到部署目录。
pub fn embedded_mirrors() -> &'static str {
    EMBEDDED_MIRRORS
}

fn parse_mirror_hosts(text: &str) -> Option<Vec<String>> {
    let v = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let hosts: Vec<String> = v
        .get("mirrors")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("base").or_else(|| m.get("url")).and_then(|b| b.as_str()))
                .map(|s| webhook::host_of(s))
                .filter(|h| !h.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if hosts.is_empty() { None } else { Some(hosts) }
}

pub fn load_mirror_hosts(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| parse_mirror_hosts(&t))
        .or_else(|| parse_mirror_hosts(EMBEDDED_MIRRORS))
        .unwrap_or_default()
}

pub fn is_github_origin(url: &str, mirror_hosts: &[String]) -> bool {
    if url.is_empty() { return false; }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://github.com/")
        || lower.starts_with("http://github.com/")
        || lower.starts_with("https://github.com")
        || lower.contains("githubusercontent.com/")
    {
        return true;
    }
    let h = webhook::host_of(url);
    if !h.is_empty() {
        return mirror_hosts.iter().any(|m| m == &h);
    }
    false
}

pub fn discover_download_dir() -> PathBuf {
    let candidates = [
        std::env::var("APPDATA").ok().map(|p| PathBuf::from(p).join("Gopeed").join("gopeed.json")),
        std::env::var("LOCALAPPDATA").ok().map(|p| PathBuf::from(p).join("Gopeed").join("gopeed.json")),
        std::env::var("USERPROFILE").ok().map(|p| PathBuf::from(p).join(".gopeed").join("gopeed.json")),
        std::env::var("USERPROFILE").ok().map(|p| PathBuf::from(p).join(".gopeed").join("storage").join("gopeed.db")),
        Some(PathBuf::from(r"D:\scoop\persist\gopeed\storage\gopeed.db")),
        Some(PathBuf::from(r"D:\scoop\apps\gopeed\current\storage\gopeed.db")),
    ];
    for c in candidates.into_iter().flatten() {
        let Ok(bytes) = fs::read(&c) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        if let Some(d) = extract_download_dir(&text) {
            let p = PathBuf::from(d);
            if p.is_dir() { return p; }
        }
    }
    std::env::var("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads"))
        .unwrap_or_else(|_| PathBuf::from("Downloads"))
}

pub fn extract_download_dir(txt: &str) -> Option<String> {
    let marker = "{\"downloadDir\"";
    let mut pos = 0;
    let mut starts = Vec::new();
    while let Some(i) = txt[pos..].find(marker) {
        starts.push(pos + i);
        pos += i + marker.len();
    }
    for i in starts.iter().rev() {
        let mut depth = 0i32;
        let mut in_str = false;
        let mut esc = false;
        let mut end = 0usize;
        for (off, c) in txt[*i..].char_indices() {
            if in_str {
                if esc { esc = false; }
                else if c == '\\' { esc = true; }
                else if c == '"' { in_str = false; }
            } else {
                match c {
                    '"' => in_str = true,
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 { end = *i + off + c.len_utf8(); break; }
                    }
                    _ => {}
                }
            }
        }
        if end > 0 {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt[*i..end]) {
                if let Some(d) = v.get("downloadDir").and_then(|d| d.as_str()) {
                    return Some(d.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_download_dir_handles_nested_badger_config() {
        let txt = r#"junk{"downloadDir":"E:\\360Downloads","proxy":{"enable":false},"deep":{"a":{"b":1}}}tail"#;
        assert_eq!(extract_download_dir(txt).as_deref(), Some(r"E:\360Downloads"));
    }

    #[test]
    fn outbox_line_format() {
        let tmp = std::env::temp_dir().join("mfl_rs_outbox_test.txt");
        let _ = fs::remove_file(&tmp);
        assert!(write_outbox_line(&tmp, r"E:\dl\app.zip", "", "fail", ""));
        let line = fs::read_to_string(&tmp).unwrap();
        let parts: Vec<&str> = line.trim().split('|').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[2], "fail");
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn discover_real_gopeed_config() {
        let p = Path::new(r"D:\scoop\persist\gopeed\storage\gopeed.db");
        if p.is_file() {
            let bytes = fs::read(p).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            let d = extract_download_dir(&text);
            assert_eq!(d.as_deref(), Some(r"E:\360Downloads"));
            assert_eq!(discover_download_dir().to_string_lossy(), r"E:\360Downloads");
        }
    }

    #[test]
    fn github_origin_filter() {
        let mirrors = vec!["ghfast.top".to_string()];
        assert!(is_github_origin("https://github.com/o/r/releases/download/v1/a.zip", &mirrors));
        assert!(is_github_origin("https://ghfast.top/https://github.com/o/r/a.zip", &mirrors));
        assert!(!is_github_origin("https://example.com/a.zip", &mirrors));
        assert!(!is_github_origin("", &mirrors));
    }

    #[test]
    fn outbox_field_sanitizes_newlines_and_pipes() {
        assert_eq!(clean_outbox_field("a|b\r\nc"), "a_b__c");
        let tmp = std::env::temp_dir().join("mfl_outbox_inject_test.txt");
        let _ = fs::remove_file(&tmp);
        assert!(write_outbox_line(&tmp, "E:\\dl\\a.zip\r\nforged||fail|1", "", "fail", ""));
        let text = fs::read_to_string(&tmp).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].split('|').count(), 4);
        assert!(!text.contains("forged||fail"));
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn log_rotation_caps_size_and_keeps_recent_lines() {
        let dir = std::env::temp_dir().join(format!("mfl_log_rot_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("service.log");
        // 每行 20 字节，上限 100 字节、保留 2 份备份 → 最多 3 个文件滚存
        for i in 0..40 {
            append_log_with_limits(&f, &format!("line-{:04}----------\n", i), 100, 2);
        }
        let cur = fs::read_to_string(&f).unwrap();
        assert!(fs::metadata(&f).unwrap().len() <= 120, "当前日志未被轮转截断");
        assert!(cur.contains("line-0039"), "最新日志应保留");
        assert!(!cur.contains("line-0000"), "最旧日志应被循环覆盖");
        assert!(log_backup_path(&f, 1).is_file());
        assert!(log_backup_path(&f, 2).is_file());
        assert!(!log_backup_path(&f, 3).exists(), "备份份数超出上限");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirror_hosts_fall_back_to_embedded_when_file_missing() {
        let hosts = load_mirror_hosts(Path::new(r"Z:\definitely-missing\builtin-mirrors.json"));
        assert!(hosts.iter().any(|h| h == "ghfast.top"), "{:?}", hosts);
        assert!(hosts.len() >= 5);
    }
}
