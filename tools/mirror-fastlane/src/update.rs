//! 更新检查：向 GitHub 公开的 Releases 接口查询最新版本，和本程序编译时内嵌的版本比对。
//!
//! 只读取公开的发布信息，不上传任何本机数据；结果在内存里缓存 10 分钟，
//! 服务启动 3 秒后预查一次，双击 exe 打开设置窗口或扩展设置页点「检查更新」时直接读缓存。

use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;

pub const REPO: &str = "morangsu/mirror-fastlane";
pub const RELEASES_URL: &str = "https://github.com/morangsu/mirror-fastlane/releases";
const CACHE_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_NOTES_CHARS: usize = 8000;

/// 当前 exe 内嵌的版本号（编译时取自仓库根 manifest.json）。
pub fn current_version() -> &'static str {
    crate::browser_ext::wanted_version()
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServiceAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseView {
    /// 原始 tag，例如 `v1.4.15`
    pub tag: String,
    /// 去掉前导 v 的版本号，例如 `1.4.15`
    pub version: String,
    pub name: String,
    pub url: String,
    pub published_at: String,
    pub notes: String,
    pub service_asset: Option<ServiceAsset>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReport {
    pub ok: bool,
    /// service / github / github-page / none（扩展直连查询时会改写为对应来源）
    pub via: String,
    pub current: String,
    pub latest: Option<String>,
    pub has_update: bool,
    pub checked_at: i64,
    pub cached: bool,
    pub releases_url: String,
    pub release: Option<ReleaseView>,
    pub error: Option<String>,
}

static CACHE: Mutex<Option<UpdateReport>> = Mutex::new(None);

/// `v1.4.15` → `Some("1.4.15")`；非法 tag 返回 None（避免拿乱码去比版本）
pub fn normalize_tag(tag: &str) -> Option<String> {
    let t = tag.trim();
    let t = t.strip_prefix('v').or_else(|| t.strip_prefix('V')).unwrap_or(t);
    if t.is_empty() {
        return None;
    }
    if !t.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    if !t.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let trimmed = t.trim_matches('.');
    if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
}

fn clamp_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// 把 GitHub `releases/latest` 的 JSON 转成更新报告需要的字段。
pub fn parse_release_json(v: &Value) -> Result<ReleaseView, String> {
    let obj = v.as_object().ok_or_else(|| "GitHub 返回的发布信息不是对象".to_string())?;
    let tag_raw = obj
        .get("tag_name")
        .and_then(|t| t.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub 发布信息缺少 tag_name".to_string())?;
    let version = normalize_tag(&tag_raw)
        .ok_or_else(|| format!("无法识别的发布 tag：{}", tag_raw))?;
    let name = obj
        .get("name")
        .and_then(|s| s.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| tag_raw.clone());
    let url = obj
        .get("html_url")
        .and_then(|s| s.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/tag/{}", RELEASES_URL, tag_raw));
    let published_at = obj
        .get("published_at")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let notes = clamp_chars(obj.get("body").and_then(|s| s.as_str()).unwrap_or("").trim(), MAX_NOTES_CHARS);
    let mut service_asset = None;
    if let Some(arr) = obj.get("assets").and_then(|a| a.as_array()) {
        for a in arr {
            let Some(n) = a.get("name").and_then(|s| s.as_str()) else { continue };
            let lower = n.to_ascii_lowercase();
            if !(lower.starts_with("mirror-fastlane-service-") && lower.ends_with(".exe")) {
                continue;
            }
            let Some(u) = a.get("browser_download_url").and_then(|s| s.as_str()) else { continue };
            if u.is_empty() { continue; }
            service_asset = Some(ServiceAsset {
                name: n.to_string(),
                url: u.to_string(),
                size: a.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
            });
            break;
        }
    }
    Ok(ReleaseView {
        tag: tag_raw,
        version,
        name,
        url,
        published_at,
        notes,
        service_asset,
    })
}

/// 纯函数：把一次查询结果（成功或失败）合成对外的更新报告，便于单测。
pub fn evaluate(current: &str, release: Result<ReleaseView, String>, now: i64, via: &str) -> UpdateReport {
    match release {
        Ok(r) => {
            let has_update = crate::browser_ext::version_lt(current, &r.version);
            UpdateReport {
                ok: true,
                via: via.to_string(),
                current: current.to_string(),
                latest: Some(r.version.clone()),
                has_update,
                checked_at: now,
                cached: false,
                releases_url: RELEASES_URL.to_string(),
                release: Some(r),
                error: None,
            }
        }
        Err(e) => UpdateReport {
            ok: false,
            via: via.to_string(),
            current: current.to_string(),
            latest: None,
            has_update: false,
            checked_at: now,
            cached: false,
            releases_url: RELEASES_URL.to_string(),
            release: None,
            error: Some(e),
        },
    }
}

fn fetch_latest() -> Result<ReleaseView, String> {
    #[cfg(windows)]
    {
        let headers = format!(
            "Accept: application/vnd.github+json\r\nUser-Agent: MirrorFastlane/{}\r\nX-GitHub-Api-Version: 2022-11-28\r\n",
            current_version()
        );
        let path = format!("/repos/{}/releases/latest", REPO);
        let Some(resp) = crate::platform::https_get("api.github.com", &path, &headers, 7000) else {
            return Err("无法连接 api.github.com（请检查网络或代理）".to_string());
        };
        match resp.status {
            200 => {
                let v: Value = serde_json::from_slice(&resp.body)
                    .map_err(|_| "GitHub 返回的发布信息无法解析".to_string())?;
                parse_release_json(&v)
            }
            403 | 429 => Err("GitHub API 匿名限额已用尽（403/429），请稍后再试，或直接打开 Release 页面".to_string()),
            404 => Err("仓库尚无已发布的 Release".to_string()),
            other => Err(format!("GitHub API 返回 HTTP {}", other)),
        }
    }
    #[cfg(not(windows))]
    {
        Err("仅 Windows 支持联网检查更新".to_string())
    }
}

fn cache_get(now: i64, allow_stale: bool) -> Option<UpdateReport> {
    let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let rep = guard.as_ref()?.clone();
    if allow_stale {
        return Some(rep);
    }
    let age = now - rep.checked_at;
    if age >= 0 && age < CACHE_TTL_MS {
        Some(rep)
    } else {
        None
    }
}

fn cache_put(rep: &UpdateReport) {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(rep.clone());
}

/// 查询更新：`force=false` 时 10 分钟内复用上次结果；网络/解析失败也会缓存，
/// 避免每次读状态都重新打网络，用户点「检查更新」时传 force=true 强制刷新。
pub fn check(force: bool, log_file: Option<&Path>) -> UpdateReport {
    let now = crate::now_ms();
    if !force {
        if let Some(mut rep) = cache_get(now, false) {
            rep.cached = true;
            return rep;
        }
    }
    let rep = evaluate(current_version(), fetch_latest(), now, "service");
    if let Some(lf) = log_file {
        crate::log(
            lf,
            &format!(
                "UPDATE check ok={} current={} latest={} has_update={} error={}",
                rep.ok,
                rep.current,
                rep.latest.as_deref().unwrap_or("<none>"),
                rep.has_update,
                rep.error.as_deref().unwrap_or("")
            ),
        );
    }
    cache_put(&rep);
    rep
}

/// `/status` 用的轻量摘要：只读缓存，不触发网络请求。
/// 返回 (最新版本号, 是否有更新)；尚未查过或查询失败时返回 None。
pub fn status_hint() -> Option<(String, bool)> {
    let rep = cache_get(crate::now_ms(), true)?;
    if !rep.ok {
        return None;
    }
    let latest = rep.latest.clone()?;
    Some((latest, rep.has_update))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_json() -> Value {
        serde_json::json!({
            "tag_name": "v1.4.15",
            "name": "Mirror Fastlane 1.4.15",
            "html_url": "https://github.com/morangsu/mirror-fastlane/releases/tag/v1.4.15",
            "published_at": "2026-12-28T10:00:00Z",
            "body": "  ## 更新内容\n- 修复若干问题\n  ",
            "assets": [
                { "name": "mirror-fastlane-edge-1.4.15.zip", "browser_download_url": "https://example.invalid/edge.zip", "size": 10 },
                { "name": "mirror-fastlane-service-1.4.15.exe", "browser_download_url": "https://example.invalid/service.exe", "size": 823808 }
            ]
        })
    }

    #[test]
    fn normalize_tag_strips_v_and_rejects_garbage() {
        assert_eq!(normalize_tag("v1.4.15").as_deref(), Some("1.4.15"));
        assert_eq!(normalize_tag(" 1.4.15 ").as_deref(), Some("1.4.15"));
        assert_eq!(normalize_tag("V2.0").as_deref(), Some("2.0"));
        assert_eq!(normalize_tag("release-1.4"), None);
        assert_eq!(normalize_tag("v"), None);
        assert_eq!(normalize_tag(""), None);
    }

    #[test]
    fn parse_release_extracts_service_asset_and_notes() {
        let rel = parse_release_json(&sample_json()).expect("parse");
        assert_eq!(rel.tag, "v1.4.15");
        assert_eq!(rel.version, "1.4.15");
        assert_eq!(rel.name, "Mirror Fastlane 1.4.15");
        assert_eq!(rel.published_at, "2026-12-28T10:00:00Z");
        assert!(rel.notes.starts_with("## 更新内容"));
        let asset = rel.service_asset.expect("service asset");
        assert_eq!(asset.name, "mirror-fastlane-service-1.4.15.exe");
        assert_eq!(asset.url, "https://example.invalid/service.exe");
        assert_eq!(asset.size, 823808);
    }

    #[test]
    fn parse_release_without_assets_or_body_is_still_ok() {
        let v = serde_json::json!({ "tag_name": "v1.4.14" });
        let rel = parse_release_json(&v).expect("parse");
        assert_eq!(rel.version, "1.4.14");
        assert!(rel.service_asset.is_none());
        assert_eq!(rel.notes, "");
        assert!(rel.url.ends_with("/releases/tag/v1.4.14"));
        assert!(parse_release_json(&serde_json::json!({ "tag_name": "bad tag" })).is_err());
        assert!(parse_release_json(&serde_json::json!({})).is_err());
    }

    #[test]
    fn evaluate_compares_versions_numerically() {
        let rel = parse_release_json(&sample_json()).unwrap();
        let newer = evaluate("1.4.14", Ok(rel.clone()), 1000, "service");
        assert!(newer.ok && newer.has_update);
        assert_eq!(newer.latest.as_deref(), Some("1.4.15"));
        let same = evaluate("1.4.15", Ok(rel.clone()), 1000, "service");
        assert!(same.ok && !same.has_update);
        let ahead = evaluate("1.5.0", Ok(rel), 1000, "service");
        assert!(ahead.ok && !ahead.has_update);
        let failed = evaluate("1.4.14", Err("离线".into()), 1000, "service");
        assert!(!failed.ok && !failed.has_update);
        assert_eq!(failed.error.as_deref(), Some("离线"));
        assert!(failed.release.is_none());
    }

    #[test]
    fn notes_are_clamped_to_limit() {
        let long = "a".repeat(MAX_NOTES_CHARS + 50);
        let v = serde_json::json!({ "tag_name": "v9.9.9", "body": long });
        let rel = parse_release_json(&v).unwrap();
        assert_eq!(rel.notes.chars().count(), MAX_NOTES_CHARS + 1);
        assert!(rel.notes.ends_with('…'));
    }

    #[test]
    fn cache_is_reused_until_stale_and_status_hint_reads_it() {
        // 用一条已缓存的报告验证缓存命中路径，不会触发真实网络请求
        let now = crate::now_ms();
        let rel = parse_release_json(&sample_json()).unwrap();
        let rep = evaluate("1.4.14", Ok(rel), now, "service");
        cache_put(&rep);
        let hit = check(false, None);
        assert!(hit.cached, "10 分钟内应命中缓存");
        assert!(hit.ok && hit.has_update);
        assert_eq!(hit.latest.as_deref(), Some("1.4.15"));
        let hint = status_hint().expect("hint");
        assert_eq!(hint.0, "1.4.15");
        assert!(hint.1);
    }
}
