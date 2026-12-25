pub mod config;
pub mod intents;
pub mod task;
pub mod verify;
pub mod webhook;
pub mod platform;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const KEEP_DAYS: i64 = 7;
pub const MAX_OUTBOX_LINES: usize = 200;
pub const MAX_RECENT: usize = 50;
pub const MAX_IDS: usize = 200;
pub const TASK_FOLDER: &str = "_mfl-tasks";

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

pub fn log(file: &Path, msg: &str) {
    let line = format!("[{}] {}\n", now_ms(), msg);
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    eprintln!("{}", line);
}

pub fn resolve_outbox_path(download_dir: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    download_dir.join(TASK_FOLDER).join("outbox.txt")
}

/// outbox 是 `|` 分隔的单行格式；清洗分隔符与换行，防止外部文件名注入伪造记录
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
    for _ in 0..6 {
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(outbox) {
            if writeln!(f, "{}", line).is_ok() {
                trim_outbox(outbox);
                return true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    false
}

pub fn trim_outbox(outbox: &Path) {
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
}

impl Default for State {
    fn default() -> Self {
        Self {
            updated_at: 0,
            mirrors: BTreeMap::new(),
            recent: Vec::new(),
            error_ids: Vec::new(),
            done_ids: Vec::new(),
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

pub fn load_mirror_hosts(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
    v.get("mirrors")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("base").or_else(|| m.get("url")).and_then(|b| b.as_str()))
                .map(|s| webhook::host_of(s))
                .filter(|h| !h.is_empty())
                .collect()
        })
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
}
