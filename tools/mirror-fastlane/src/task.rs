use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use crate::{file_mtime_ms, now_ms, TASK_FOLDER};

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TaskFile {
    #[serde(default)]
    pub v: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub expected: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub ts: i64,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default, alias = "assetId")]
    pub asset_id: i64,
    #[serde(default)]
    pub size: i64,
}

pub fn is_task_shape(t: &TaskFile) -> bool {
    t.v == 2 && !t.name.is_empty() && t.url.starts_with("https://github.com/")
}

pub struct TaskEntry {
    pub path: PathBuf,
    pub root: PathBuf,
    pub task: TaskFile,
}

pub fn read_task_file(p: &Path) -> Option<TaskFile> {
    let raw = fs::read_to_string(p).ok()?;
    let t: TaskFile = serde_json::from_str(&raw).ok()?;
    if is_task_shape(&t) { Some(t) } else { None }
}

pub fn collect_task_files(dirs: &[PathBuf], extra_task_dir: Option<&Path>) -> Vec<TaskEntry> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut scans: Vec<(PathBuf, PathBuf, &str)> = Vec::new();
    for d in dirs {
        scans.push((d.join(TASK_FOLDER), d.clone(), ".task.json"));
        scans.push((d.clone(), d.clone(), ".json"));
    }
    if let Some(td) = extra_task_dir {
        scans.push((td.to_path_buf(), td.parent().unwrap_or(td).to_path_buf(), ".task.json"));
    }
    for (dir, root, suffix) in scans {
        if !dir.is_dir() { continue; }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() { continue; }
            let name = ent.file_name().to_string_lossy().to_string();
            if !name.ends_with(suffix) { continue; }
            if !seen.insert(p.clone()) { continue; }
            if let Some(task) = read_task_file(&p) {
                out.push(TaskEntry { path: p, root: root.clone(), task });
            }
        }
    }
    out
}

pub fn remove_task_file(p: &Path) {
    let _ = fs::remove_file(p);
}

pub fn canonical_name(name: &str) -> String {
    if name.is_empty() { return String::new(); }
    let (stem, ext) = split_name(name);
    let stem = trim_suffix(&stem, " (n)");
    format!("{}{}", stem.to_ascii_lowercase(), ext.to_ascii_lowercase())
}

fn trim_suffix(s: &str, _hint: &str) -> String {
    // 去掉末尾的 " (12)" 副本编号
    if let Some(pos) = s.rfind(" (") {
        let tail = &s[pos + 2..];
        if tail.ends_with(')') {
            let digits = &tail[..tail.len() - 1];
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return s[..pos].to_string();
            }
        }
    }
    s.to_string()
}

fn split_name(name: &str) -> (String, String) {
    let leaf = name.rsplit(['\\', '/']).next().unwrap_or(name);
    match leaf.rfind('.') {
        Some(i) if i > 0 => (leaf[..i].to_string(), leaf[i..].to_string()),
        _ => (leaf.to_string(), String::new()),
    }
}

fn strip_copy_suffix(s: &str) -> String {
    if s.len() >= 2 {
        let last = s.as_bytes()[s.len() - 1];
        let before = s.as_bytes()[s.len() - 2];
        if last.is_ascii_digit() && (before == b'_' || before == b'-') {
            let stem = &s[..s.len() - 2];
            if !stem.is_empty() && !stem.ends_with(|c: char| c == '_' || c == '-') {
                return stem.to_string();
            }
        }
    }
    s.to_string()
}

pub fn test_name_match(task_name: &str, file_name: &str) -> bool {
    let a = canonical_name(task_name);
    let b = canonical_name(file_name);
    if a.is_empty() || b.is_empty() { return false; }
    if a == b { return true; }
    let (task_base, _) = split_name(&a);
    if strip_copy_suffix(&task_base) != task_base { return false; }
    let (file_base, file_ext) = split_name(&b);
    let stripped = format!("{}{}", strip_copy_suffix(&file_base).to_ascii_lowercase(), file_ext.to_ascii_lowercase());
    a == stripped
}

const TEMP_EXT: &[&str] = &[".tmp", ".part", ".partial", ".dwl", ".dwl2", ".aria2", ".!ut", ".crdownload", ".opdownload"];

pub struct FoundFile {
    pub path: PathBuf,
    pub name: String,
    pub mtime: i64,
}

fn copy_variant_ok(name: &str, base: &str, ext: &str) -> bool {
    if name == format!("{}{}", base, ext) { return true; }
    let Some(rest) = name.strip_prefix(base).and_then(|s| s.strip_suffix(ext)) else {
        return false;
    };
    if rest.is_empty() { return true; }
    if let Some(digits) = rest.strip_prefix(" (").and_then(|s| s.strip_suffix(')')) {
        return !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit());
    }
    let digits = rest.strip_prefix('_').or_else(|| rest.strip_prefix('-'));
    digits.map(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit())).unwrap_or(false)
}

pub fn find_downloaded_file(dirs: &[PathBuf], name: &str, task_ts: i64) -> Option<FoundFile> {
    let (base, ext) = split_name(name);
    if base.is_empty() { return None; }
    let after = if task_ts > 0 { task_ts - 5000 } else { 0 };
    let mut best: Option<FoundFile> = None;
    for dir in dirs {
        if !dir.is_dir() { continue; }
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for ent in rd.flatten() {
                let p = ent.path();
                let Ok(ft) = ent.file_type() else { continue };
                if ft.is_dir() {
                    if !ent.file_name().to_string_lossy().eq(TASK_FOLDER) { stack.push(p); }
                    continue;
                }
                if !ft.is_file() { continue; }
                let fname = ent.file_name().to_string_lossy().to_string();
                if fname.contains(&format!("\\{}\\", TASK_FOLDER)) { continue; }
                let (_, fext) = split_name(&fname);
                if TEMP_EXT.contains(&fext.to_ascii_lowercase().as_str()) { continue; }
                let Ok(meta) = ent.metadata() else { continue };
                if meta.len() == 0 { continue; }
                if !copy_variant_ok(&fname, &base, &ext) { continue; }
                let mtime = file_mtime_ms(&p);
                if after > 0 && mtime > 0 && mtime < after { continue; }
                if best.as_ref().map(|b| mtime > b.mtime).unwrap_or(true) {
                    best = Some(FoundFile { path: p, name: fname, mtime });
                }
            }
        }
    }
    best
}

pub fn clear_stale_tasks(dirs: &[PathBuf], days: i64) -> usize {
    let cut = now_ms() - days * 86_400_000;
    let mut removed = 0;
    for d in dirs {
        let mut cands = Vec::new();
        let td = d.join(TASK_FOLDER);
        if td.is_dir() {
            if let Ok(rd) = fs::read_dir(&td) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_file() && e.file_name().to_string_lossy().ends_with(".task.json") { cands.push(p); }
                }
            }
        }
        if let Ok(rd) = fs::read_dir(d) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_file() && e.file_name().to_string_lossy().ends_with(".json") { cands.push(p); }
            }
        }
        for p in cands {
            if file_mtime_ms(&p) >= cut { continue; }
            if p.parent() == Some(d.as_path()) && read_task_file(&p).is_none() { continue; }
            if fs::remove_file(&p).is_ok() { removed += 1; }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_shape_rejects_foreign_json() {
        let t: TaskFile = serde_json::from_str(r#"{"v":2,"name":"a.zip","url":"https://github.com/o/r/a.zip"}"#).unwrap();
        assert!(is_task_shape(&t));
        let t2: TaskFile = serde_json::from_str(r#"{"v":2,"name":"a.zip","url":"https://example.com/a.zip"}"#).unwrap();
        assert!(!is_task_shape(&t2));
    }

    #[test]
    fn task_file_parses_camelcase_asset_id() {
        let t: TaskFile = serde_json::from_str(
            r#"{"v":2,"name":"a.zip","url":"https://github.com/o/r/a.zip","assetId":12345}"#).unwrap();
        assert_eq!(t.asset_id, 12345);
    }

    #[test]
    fn name_match_is_one_way() {
        assert!(test_name_match("pkg.zip", "pkg (1).zip"));
        assert!(test_name_match("pkg.zip", "pkg_2.zip"));
        assert!(!test_name_match("app_2.zip", "app.zip"));
        assert!(!test_name_match("pkg.zip", "other.zip"));
    }

    #[test]
    fn copy_variant() {
        assert!(copy_variant_ok("app.zip", "app", ".zip"));
        assert!(copy_variant_ok("app (2).zip", "app", ".zip"));
        assert!(copy_variant_ok("app_2.zip", "app", ".zip"));
        assert!(copy_variant_ok("app-3.zip", "app", ".zip"));
        assert!(!copy_variant_ok("app_2_extra.zip", "app", ".zip"));
        assert!(!copy_variant_ok("application.zip", "app", ".zip"));
    }
}
