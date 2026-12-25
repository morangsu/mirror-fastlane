use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;

use crate::intents::Intent;
use crate::{log, write_outbox_line};

pub fn sha256_file(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

#[derive(Debug, Clone)]
pub struct RemoteAsset {
    pub state: String,
    pub digest: String,
    pub size: i64,
    pub note: String,
}

impl RemoteAsset {
    fn new(state: &str, digest: &str, size: i64, note: &str) -> Self {
        Self { state: state.into(), digest: digest.into(), size, note: note.into() }
    }
}

fn valid_repo(repo: &str) -> bool {
    !repo.is_empty()
        && repo.len() <= 200
        && repo.split('/').count() == 2
        && repo.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' || c == '/')
}

fn digest_of(v: &serde_json::Value) -> Option<String> {
    let d = v.get("digest")?.as_str()?;
    let hex = d.strip_prefix("sha256:")?;
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) { return None; }
    Some(hex.to_ascii_lowercase())
}

fn size_of(v: &serde_json::Value) -> i64 {
    v.get("size").and_then(|s| s.as_i64()).unwrap_or(0)
}

fn get_api_token(token_file: Option<&Path>, default_file: &Path) -> String {
    #[cfg(windows)]
    { crate::platform::get_api_token(token_file, default_file) }
    #[cfg(not(windows))]
    {
        let _ = (token_file, default_file);
        std::env::var("GITHUB_TOKEN").unwrap_or_default()
    }
}

fn https_get(host: &str, path: &str, headers: &str, timeout_ms: u32) -> Option<(u32, Vec<u8>)> {
    #[cfg(windows)]
    { crate::platform::https_get(host, path, headers, timeout_ms).map(|r| (r.status, r.body)) }
    #[cfg(not(windows))]
    { let _ = (host, path, headers, timeout_ms); None }
}

pub fn get_remote_asset(
    repo: &str,
    tag: &str,
    asset_id: i64,
    asset_name: &str,
    token_file: Option<&Path>,
    default_token_file: &Path,
    no_net: bool,
    log_file: &Path,
) -> RemoteAsset {
    if no_net { return RemoteAsset::new("skipped", "", 0, "已关闭回源复核"); }
    if !valid_repo(repo) { return RemoteAsset::new("unavailable", "", 0, "缺少仓库锚点，无法回源"); }

    let tok = get_api_token(token_file, default_token_file);
    let mut headers = String::from("Accept: application/vnd.github+json\r\nUser-Agent: mfl-hash-hook\r\n");
    if !tok.is_empty() {
        headers.push_str("Authorization: Bearer ");
        headers.push_str(&tok);
        headers.push_str("\r\n");
    }

    let mut paths = Vec::new();
    if asset_id > 0 {
        paths.push(format!("/repos/{}/releases/assets/{}", repo, asset_id));
    }
    if !tag.is_empty() {
        paths.push(format!("/repos/{}/releases/tags/{}", repo, urlencode(tag)));
    } else {
        paths.push(format!("/repos/{}/releases?per_page=5", repo));
    }

    let mut last_status = 0u32;
    let mut single = false;
    let mut resp: Option<serde_json::Value> = None;
    for p in &paths {
        if let Some((status, body)) = https_get("api.github.com", p, &headers, 8000) {
            last_status = status;
            if (200..300).contains(&status) {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
                    single = p.contains("/releases/assets/");
                    resp = Some(v);
                    break;
                }
            }
        }
    }
    let Some(v) = resp else {
        let msg = if [401, 403, 429].contains(&last_status) {
            if tok.is_empty() { "匿名 API 限额用尽（403/429）；配置 auth.txt 或 GITHUB_TOKEN 可解除" }
            else { "API 限速或凭证不被接受" }
        } else { "回源网络请求失败" };
        log(log_file, &format!("回源失败（{}）：{}", if tok.is_empty() { "匿名" } else { "已带凭据" }, msg));
        return RemoteAsset::new("unavailable", "", 0, &format!("回源失败：{}", msg));
    };

    if single {
        if let Some(d) = digest_of(&v) {
            return RemoteAsset::new("ok", &d, size_of(&v), "");
        }
        return RemoteAsset::new("nodigest", "", size_of(&v), "GitHub 未提供该资产的 digest");
    }

    let arr = v.as_array().and_then(|a| a.first()).unwrap_or(&v);
    let assets = match arr.get("assets").and_then(|a| a.as_array()) {
        Some(a) => a,
        None => return RemoteAsset::new("unavailable", "", 0, "回源没找到对应的 release"),
    };
    let mut hit = None;
    if asset_id > 0 {
        hit = assets.iter().find(|a| a.get("id").and_then(|i| i.as_i64()) == Some(asset_id));
    }
    if hit.is_none() && !asset_name.is_empty() {
        hit = assets.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some(asset_name));
    }
    let Some(a) = hit else {
        return RemoteAsset::new("unavailable", "", 0, "回源时该资产已不存在（可能被替换或删除）");
    };
    if let Some(d) = digest_of(a) {
        RemoteAsset::new("ok", &d, size_of(a), "")
    } else {
        RemoteAsset::new("nodigest", "", size_of(a), "GitHub 未提供该资产的 digest")
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trust {
    pub verdict: String,
    pub label: String,
    pub detail: String,
}

pub fn resolve_trust(actual: &str, expected: &str, remote: Option<&RemoteAsset>) -> Trust {
    fn t(verdict: &str, label: &str, detail: &str) -> Trust {
        Trust { verdict: verdict.into(), label: label.into(), detail: detail.into() }
    }
    if expected.is_empty() {
        return t("none", "未取得官方哈希，仅报告本地值", "");
    }
    let exp = expected.to_ascii_lowercase();
    if let Some(r) = remote {
        if r.state == "ok" {
            if r.digest != exp {
                return t("conflict", "哈希来源冲突：期望哈希与 GitHub API 不一致",
                    &format!("期望哈希 {}\nGitHub API {}", exp, r.digest));
            }
            if actual == exp {
                return t("pass", "已回源 GitHub API 复核一致", "");
            }
            return t("fail", "哈希与 GitHub API 一致，但文件内容不符", "");
        }
    }
    if actual != exp {
        return t("fail", "哈希不一致，文件可能损坏或被篡改", "");
    }
    let why = remote.map(|r| r.note.clone()).unwrap_or_else(|| "未做回源复核".into());
    t("pass-unverified", &format!("仅凭扩展传入的期望哈希通过（{}）", why), "")
}

pub struct VerifyOutcome {
    pub actual: String,
    pub trust: Trust,
}

pub fn invoke_verify(
    file_path: &Path,
    display_name: &str,
    expected: &str,
    expected_source: &str,
    remote: Option<&RemoteAsset>,
    expected_size: i64,
    task_file: Option<&Path>,
    outbox: &Path,
    log_file: &Path,
    no_notify: bool,
) -> Option<VerifyOutcome> {
    let name = if display_name.is_empty() {
        file_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
    } else { display_name.to_string() };
    if !file_path.is_file() {
        log(log_file, &format!("文件不存在: {}", file_path.display()));
        notify(no_notify, "校验未能进行", &format!("{}\n尚未出现在磁盘上", name));
        return None;
    }
    let Some(actual) = sha256_file(file_path) else {
        log(log_file, &format!("无法计算哈希: {}", file_path.display()));
        return None;
    };
    let trust = resolve_trust(&actual, expected, remote);
    let len = fs::metadata(file_path).map(|m| m.len() as i64).unwrap_or(0);
    let want = if expected_size > 0 { expected_size }
        else { remote.map(|r| r.size).unwrap_or(0) };
    let size_note = if want > 0 && len != want {
        log(log_file, &format!("大小不一致: {} != {}", len, want));
        format!("\n大小异常：本地 {} 字节 / 官方 {} 字节", len, want)
    } else { String::new() };

    let (state, tag) = match trust.verdict.as_str() {
        "fail" => ("fail", "fail"),
        "conflict" => ("conflict", "conflict"),
        "pass" => ("ok", "pass"),
        "pass-unverified" => ("ok", "pass-unverified"),
        _ => ("ok", "none"),
    };
    write_outbox_line(outbox, &file_path.to_string_lossy(), &actual, state, tag);

    let src = if expected_source.is_empty() { "公告值" } else { expected_source };
    match trust.verdict.as_str() {
        "none" => notify(no_notify, "已计算哈希", &format!("{}\n未取得官方哈希，仅报告本地值", name)),
        "conflict" => notify(no_notify, "哈希来源被改动",
            &format!("{}\n{}\n不要相信传入的期望哈希，请核对后重下", name, trust.detail)),
        "pass" => notify(no_notify, "校验通过",
            &format!("{}\nSHA-256 与 {} 一致；{}{}", name, src, trust.label, size_note)),
        "pass-unverified" => notify(no_notify, "校验通过（未复核）",
            &format!("{}\nSHA-256 与 {} 一致；{}{}", name, src, trust.label, size_note)),
        _ => notify(no_notify, "校验失败",
            &format!("{}\n{}{}\n建议重新下载", name, trust.label, size_note)),
    }
    if let Some(tf) = task_file { let _ = fs::remove_file(tf); }
    Some(VerifyOutcome { actual, trust })
}

pub fn notify(no_notify: bool, title: &str, body: &str) {
    if no_notify { return; }
    #[cfg(windows)]
    let _ = crate::platform::show_toast(title, body);
    #[cfg(not(windows))]
    let _ = (title, body);
}

pub fn verify_with_intent(
    file_path: &Path,
    display_name: &str,
    intent: &Intent,
    outbox: &Path,
    token_file: Option<&Path>,
    default_token_file: &Path,
    log_file: &Path,
    no_net: bool,
    no_notify: bool,
) -> Option<VerifyOutcome> {
    let expected = intent.expected.to_ascii_lowercase();
    let remote = if !expected.is_empty() {
        Some(get_remote_asset(&intent.repo, &intent.tag, intent.asset_id,
            &intent.name, token_file, default_token_file, no_net, log_file))
    } else { None };
    invoke_verify(file_path, display_name, &expected, &intent.source, remote.as_ref(),
        intent.size, None, outbox, log_file, no_notify)
}

pub fn verify_explicit_path(
    file_path: &Path,
    dirs: &[std::path::PathBuf],
    outbox: &Path,
    token_file: Option<&Path>,
    default_token_file: &Path,
    log_file: &Path,
    no_net: bool,
    no_notify: bool,
) -> Option<VerifyOutcome> {
    let leaf = file_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let entries = crate::task::collect_task_files(dirs, None);
    let mut hit = None;
    for e in &entries {
        if crate::task::test_name_match(&e.task.name, &leaf) {
            hit = Some(e);
            break;
        }
    }
    let Some(e) = hit else {
        log(log_file, &format!("没有对应的校验任务，跳过: {}", leaf));
        return None;
    };
    let expected = e.task.expected.to_ascii_lowercase();
    let remote = if !expected.is_empty() {
        Some(get_remote_asset(&e.task.repo, &e.task.tag, e.task.asset_id,
            &e.task.name, token_file, default_token_file, no_net, log_file))
    } else { None };
    invoke_verify(file_path, &leaf, &expected, &e.task.source, remote.as_ref(),
        e.task.size, Some(&e.path), outbox, log_file, no_notify)
}

pub fn verify_pending_tasks(
    dirs: &[std::path::PathBuf],
    outbox: &Path,
    token_file: Option<&Path>,
    default_token_file: &Path,
    log_file: &Path,
    no_net: bool,
    no_notify: bool,
) -> usize {
    let entries = crate::task::collect_task_files(dirs, None);
    let mut handled = 0usize;
    for e in entries {
        let search_dirs = std::iter::once(e.root.clone())
            .chain(dirs.iter().filter(|d| *d != &e.root).cloned())
            .collect::<Vec<_>>();
        let mut found = crate::task::find_downloaded_file(&search_dirs, &e.task.name, e.task.ts);
        if found.is_none() {
            let age = crate::now_ms() - crate::file_mtime_ms(&e.path);
            if age < 120_000 {
                for _ in 0..3 {
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    found = crate::task::find_downloaded_file(&search_dirs, &e.task.name, e.task.ts);
                    if found.is_some() { break; }
                }
            } else if age > 300_000 {
                crate::task::remove_task_file(&e.path);
                continue;
            } else {
                continue;
            }
        }
        let Some(f) = found else { continue };
        let expected = e.task.expected.to_ascii_lowercase();
        let remote = if !expected.is_empty() {
            Some(get_remote_asset(&e.task.repo, &e.task.tag, e.task.asset_id,
                &e.task.name, token_file, default_token_file, no_net, log_file))
        } else { None };
        if invoke_verify(&f.path, &e.task.name, &expected, &e.task.source, remote.as_ref(),
            e.task.size, Some(&e.path), outbox, log_file, no_notify).is_some()
        {
            handled += 1;
        }
    }
    handled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_matrix() {
        let actual = "a".repeat(64);
        let exp = actual.clone();
        assert_eq!(resolve_trust(&actual, "", None).verdict, "none");
        assert_eq!(resolve_trust(&actual, &exp, None).verdict, "pass-unverified");
        assert_eq!(resolve_trust(&"b".repeat(64), &exp, None).verdict, "fail");
        let ok = RemoteAsset::new("ok", &exp, 10, "");
        assert_eq!(resolve_trust(&actual, &exp, Some(&ok)).verdict, "pass");
        assert_eq!(resolve_trust(&"b".repeat(64), &exp, Some(&ok)).verdict, "fail");
        let conflict = RemoteAsset::new("ok", &"c".repeat(64), 10, "");
        assert_eq!(resolve_trust(&actual, &exp, Some(&conflict)).verdict, "conflict");
    }

    #[test]
    fn sha256_known_value() {
        let tmp = std::env::temp_dir().join("mfl_rs_sha_test.bin");
        fs::write(&tmp, b"abc").unwrap();
        assert_eq!(sha256_file(&tmp).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let _ = fs::remove_file(&tmp);
    }
}
