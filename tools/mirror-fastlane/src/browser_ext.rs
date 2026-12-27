//! 浏览器扩展集成：在管理员自举阶段检测 Edge / Firefox 中「镜像快车道」是否
//! 已安装且不是最新；若缺失或过旧，写入浏览器企业策略让浏览器从官方商店
//! 自动安装/更新（Edge Add-ons 与 Firefox AMO）。
//!
//! 现实边界（已核实）：
//! - Edge 在非域/非企业管理的个人 Windows 上，`ExtensionInstallForcelist` 只允许
//!   强制安装 Edge 加载项商店内的扩展（本扩展已上架），自托管 CRX 会被阻止；
//!   因此这里只写商店 ID + 商店 update_url，不打包/不侧载 CRX。
//! - Firefox `ExtensionSettings` 的 `normal_installed` + AMO `latest.xpi` 需要
//!   `REG_MULTI_SZ` 单行 JSON（bug 1750233：REG_SZ 不被接受）。
//! - Chrome 未上架 Chrome 应用商店，无法用同样方式自动安装，只报告检测结果。
//! - 策略写入 HKLM 需要管理员（在 `--setup-elevated` 阶段执行）；已有策略值
//!   一律保留，不覆盖其他扩展、不覆盖同 ID 的既有配置。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_MULTI_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ,
};

use crate::platform::wide;
use crate::{log, now_ms};

pub const EDGE_EXT_ID: &str = "nepmckdmhghlfbdbmpojnncmcookfpem";
pub const EDGE_UPDATE_URL: &str = "https://edge.microsoft.com/extensionwebstorebase/v1/crx";
const EDGE_POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\Edge\ExtensionInstallForcelist";

pub const FIREFOX_EXT_ID: &str = "mirror-fastlane@morangsu.github.io";
/// AMO 的 latest.xpi 永远指向最新已发布版本；中文 slug「镜像快车道」按 UTF-8 百分号编码
pub const FIREFOX_INSTALL_URL: &str =
    "https://addons.mozilla.org/firefox/downloads/latest/%E9%95%9C%E5%83%8F%E5%BF%AB%E8%BD%A6%E9%81%93/latest.xpi";
const FIREFOX_POLICY_KEY: &str = r"SOFTWARE\Policies\Mozilla\Firefox";
const FIREFOX_POLICY_VALUE: &str = "ExtensionSettings";

const KEY_READ_WRITE_64: u32 = KEY_READ | KEY_WRITE | 0x0100; // KEY_WOW64_64KEY
const KEY_READ_64: u32 = KEY_READ | 0x0100;

/// 期望的扩展版本：编译时读取仓库根 manifest.json 的 version
pub fn wanted_version() -> &'static str {
    env!("MFL_EXT_VERSION")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPaths {
    pub local_appdata: PathBuf,
    pub appdata: PathBuf,
}

impl UserPaths {
    pub fn current() -> Self {
        let base = |var: &str| std::env::var_os(var).map(PathBuf::from).unwrap_or_default();
        Self {
            local_appdata: base("LOCALAPPDATA"),
            appdata: base("APPDATA"),
        }
    }

    pub fn from_args(local: Option<String>, roaming: Option<String>) -> Self {
        let cur = Self::current();
        let pick = |v: Option<String>, fallback: PathBuf| -> PathBuf {
            match v.map(|s| s.trim().to_string()) {
                Some(s) if !s.is_empty() => PathBuf::from(s),
                _ => fallback,
            }
        };
        Self {
            local_appdata: pick(local, cur.local_appdata),
            appdata: pick(roaming, cur.appdata),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserEntry {
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension_version: Option<String>,
    /// up-to-date / policy-written / policy-present / policy-conflict / not-installed / failed / not-in-store
    pub action: String,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionsReport {
    pub wanted_version: String,
    pub updated_at: i64,
    pub edge: BrowserEntry,
    pub firefox: BrowserEntry,
    pub chrome: BrowserEntry,
}

// ---------------------------------------------------------------------------
// 版本号与纯逻辑（可单测）
// ---------------------------------------------------------------------------

pub fn version_parts(v: &str) -> Vec<u64> {
    v.trim()
        .split('.')
        .map(|seg| {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        })
        .collect()
}

/// a 是否小于 b（按数字段比较，缺段视为 0；非法版本按 0 处理）
pub fn version_lt(a: &str, b: &str) -> bool {
    let pa = version_parts(a);
    let pb = version_parts(b);
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        if x != y {
            return x < y;
        }
    }
    false
}

/// Edge ExtensionInstallForcelist 的值里是否已有本扩展 ID；若有返回 None，
/// 否则返回下一个可用的数字值名（从 1 开始，不覆盖已有项）。
pub fn next_forcelist_value_name(existing: &[(String, String)], ext_id: &str) -> Option<String> {
    let mut used = Vec::new();
    for (name, data) in existing {
        let first = data.split(';').next().unwrap_or("").trim();
        if first.eq_ignore_ascii_case(ext_id) {
            return None;
        }
        if let Ok(n) = name.trim().parse::<u32>() {
            used.push(n);
        }
    }
    let mut n = 1u32;
    while used.contains(&n) {
        n += 1;
    }
    Some(n.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirefoxMerge {
    Unchanged(String),
    Changed(String),
    Conflict(String),
}

/// 合并 Firefox `ExtensionSettings` JSON：保留其他扩展与 `*` 设置，只给本扩展
/// 增加/更新 `normal_installed` + AMO install_url；若管理员已把本扩展设为
/// `blocked` 则返回冲突，不与其对抗。
pub fn merge_firefox_policy(existing: Option<&str>, install_url: &str) -> Result<FirefoxMerge, String> {
    let raw = existing.unwrap_or("").trim();
    let mut root: serde_json::Value = if raw.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(raw).map_err(|e| format!("现有 ExtensionSettings 不是合法 JSON：{}", e))?
    };
    let before = root.clone();
    let obj = root
        .as_object_mut()
        .ok_or_else(|| "现有 ExtensionSettings 不是 JSON 对象".to_string())?;
    let entry = obj
        .entry(FIREFOX_EXT_ID.to_string())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(e) = entry.as_object() {
        if e.get("installation_mode").and_then(|v| v.as_str()) == Some("blocked") {
            return Ok(FirefoxMerge::Conflict("Firefox 策略已把本扩展设为 blocked".into()));
        }
    }
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    let e = entry.as_object_mut().unwrap();
    let mode_ok = matches!(
        e.get("installation_mode").and_then(|v| v.as_str()),
        Some("normal_installed") | Some("force_installed")
    );
    let url_ok = e.get("install_url").and_then(|v| v.as_str()) == Some(install_url);
    if mode_ok && url_ok {
        return Ok(FirefoxMerge::Unchanged(root.to_string()));
    }
    e.insert("installation_mode".into(), serde_json::Value::String("normal_installed".into()));
    e.insert("install_url".into(), serde_json::Value::String(install_url.to_string()));
    if root == before {
        Ok(FirefoxMerge::Unchanged(root.to_string()))
    } else {
        Ok(FirefoxMerge::Changed(root.to_string()))
    }
}

/// 解析 Firefox ExtensionSettings 的 REG_MULTI_SZ / REG_SZ 字节为单个 JSON 字符串。
pub fn decode_policy_text(kind: u32, data: &[u8]) -> Result<String, String> {
    if kind != REG_SZ && kind != REG_EXPAND_SZ && kind != REG_MULTI_SZ {
        return Err(format!("不支持的注册表值类型：{}", kind));
    }
    if data.len() % 2 != 0 {
        return Err("注册表字符串长度为奇数".into());
    }
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    // 单字符串策略：取第一个 NUL 之前的内容（REG_MULTI_SZ 末尾有双 NUL）
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16(&units[..end]).map_err(|_| "注册表字符串不是合法 UTF-16".to_string())
}

pub fn encode_multi_sz_one(s: &str) -> Vec<u8> {
    let mut units: Vec<u16> = s.encode_utf16().collect();
    units.push(0);
    units.push(0);
    let mut out = Vec::with_capacity(units.len() * 2);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// 注册表工具
// ---------------------------------------------------------------------------

fn reg_query_raw(root: HKEY, sub: &str, name: &str) -> Option<(u32, Vec<u8>)> {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, wide(sub).as_ptr(), 0, KEY_READ_64, &mut key) != 0 {
            return None;
        }
        let mut kind = 0u32;
        let mut len = 0u32;
        let rc = RegQueryValueExW(
            key,
            wide(name).as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut len,
        );
        if rc != 0 && rc != 234 {
            RegCloseKey(key);
            return None;
        }
        let mut buf = vec![0u8; len as usize + 2];
        let mut len2 = buf.len() as u32;
        let rc2 = RegQueryValueExW(
            key,
            wide(name).as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr(),
            &mut len2,
        );
        RegCloseKey(key);
        if rc2 != 0 {
            return None;
        }
        buf.truncate(len2 as usize);
        Some((kind, buf))
    }
}

fn reg_enum_string_values(root: HKEY, sub: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, wide(sub).as_ptr(), 0, KEY_READ_64, &mut key) != 0 {
            return out;
        }
        let mut idx = 0u32;
        loop {
            let mut name_buf = [0u16; 512];
            let mut name_len = name_buf.len() as u32;
            let rc = RegEnumValueW(
                key,
                idx,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if rc != 0 {
                break;
            }
            idx += 1;
            let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            if let Some((kind, bytes)) = reg_query_raw(root, sub, &name) {
                if kind == REG_SZ || kind == REG_EXPAND_SZ {
                    let text = decode_policy_text(kind, &bytes).unwrap_or_default();
                    out.push((name, text));
                }
            }
        }
        RegCloseKey(key);
    }
    out
}

fn reg_create(root: HKEY, sub: &str) -> Option<HKEY> {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let mut disp = 0u32;
        let rc = RegCreateKeyExW(
            root,
            wide(sub).as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ_WRITE_64,
            std::ptr::null(),
            &mut key,
            &mut disp,
        );
        if rc != 0 || key.is_null() {
            None
        } else {
            Some(key)
        }
    }
}

fn reg_set_raw(root: HKEY, sub: &str, name: &str, kind: u32, data: &[u8]) -> Result<(), String> {
    let Some(key) = reg_create(root, sub) else {
        return Err(format!("无法创建/打开注册表键 HKLM\\{}", sub));
    };
    let rc = unsafe {
        RegSetValueExW(
            key,
            wide(name).as_ptr(),
            0,
            kind,
            data.as_ptr(),
            data.len() as u32,
        )
    };
    unsafe { RegCloseKey(key); }
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("写入注册表值 HKLM\\{}\\{} 失败（错误码 {}）", sub, name, rc))
    }
}

fn reg_string_bytes(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().chain(Some(0)).collect();
    let mut out = Vec::with_capacity(units.len() * 2);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// 浏览器与扩展检测
// ---------------------------------------------------------------------------

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn edge_installed() -> bool {
    for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
        if let Some(base) = env_path(var) {
            if base.join(r"Microsoft\Edge\Application\msedge.exe").is_file() {
                return true;
            }
        }
    }
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        if reg_query_raw(root, r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\msedge.exe", "")
            .is_some()
        {
            return true;
        }
    }
    false
}

fn firefox_installed() -> bool {
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = env_path(var) {
            if base.join(r"Mozilla Firefox\firefox.exe").is_file() {
                return true;
            }
        }
    }
    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        if reg_query_raw(root, r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\firefox.exe", "")
            .is_some()
        {
            return true;
        }
    }
    false
}

fn chrome_installed() -> bool {
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = env_path(var) {
            if base.join(r"Google\Chrome\Application\chrome.exe").is_file() {
                return true;
            }
        }
    }
    false
}

/// 扫描 Edge 各配置目录：返回（最高已安装版本，涉及 profile 名列表）
fn edge_installed_version(paths: &UserPaths, ext_id: &str) -> (Option<String>, Vec<String>) {
    let root = paths.local_appdata.join(r"Microsoft\Edge\User Data");
    let mut best: Option<String> = None;
    let mut profiles = Vec::new();
    let Ok(rd) = std::fs::read_dir(&root) else {
        return (None, profiles);
    };
    for ent in rd.flatten() {
        let dir = ent.path();
        if !dir.is_dir() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().to_string();
        let prefs = dir.join("Secure Preferences");
        let mut found_here = false;
        if let Ok(text) = std::fs::read_to_string(&prefs) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(ver) = v
                    .get("extensions")
                    .and_then(|e| e.get("settings"))
                    .and_then(|s| s.get(ext_id))
                    .and_then(|e| e.get("manifest"))
                    .and_then(|m| m.get("version"))
                    .and_then(|x| x.as_str())
                {
                    if !ver.trim().is_empty() {
                        found_here = true;
                        if best.as_deref().map(|b| version_lt(b, ver)).unwrap_or(true) {
                            best = Some(ver.trim().to_string());
                        }
                    }
                }
            }
        }
        // 目录兜底：Extensions\<id>\<version>\manifest.json
        let ext_dir = dir.join("Extensions").join(ext_id);
        if let Ok(vers) = std::fs::read_dir(&ext_dir) {
            for vent in vers.flatten() {
                let vdir = vent.path();
                if !vdir.is_dir() {
                    continue;
                }
                let manifest = vdir.join("manifest.json");
                if !manifest.is_file() {
                    continue;
                }
                let mut ver = vent.file_name().to_string_lossy().to_string();
                if let Ok(mt) = std::fs::read_to_string(&manifest) {
                    if let Ok(mv) = serde_json::from_str::<serde_json::Value>(&mt) {
                        if let Some(v) = mv.get("version").and_then(|x| x.as_str()) {
                            if !v.trim().is_empty() {
                                ver = v.trim().to_string();
                            }
                        }
                    }
                }
                found_here = true;
                if best.as_deref().map(|b| version_lt(b, &ver)).unwrap_or(true) {
                    best = Some(ver);
                }
            }
        }
        if found_here {
            profiles.push(name);
        }
    }
    (best, profiles)
}

/// 扫描 Firefox 各 profile 的 extensions.json：返回（最高版本，涉及 profile 名）
fn firefox_installed_version(paths: &UserPaths, ext_id: &str) -> (Option<String>, Vec<String>) {
    let root = paths.appdata.join(r"Mozilla\Firefox\Profiles");
    let mut best: Option<String> = None;
    let mut profiles = Vec::new();
    let Ok(rd) = std::fs::read_dir(&root) else {
        return (None, profiles);
    };
    for ent in rd.flatten() {
        let dir = ent.path();
        let f = dir.join("extensions.json");
        let Ok(text) = std::fs::read_to_string(&f) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let Some(addons) = v.get("addons").and_then(|a| a.as_array()) else { continue };
        for a in addons {
            if a.get("id").and_then(|x| x.as_str()) == Some(ext_id) {
                if let Some(ver) = a.get("version").and_then(|x| x.as_str()) {
                    if !ver.trim().is_empty() {
                        if best.as_deref().map(|b| version_lt(b, ver.trim())).unwrap_or(true) {
                            best = Some(ver.trim().to_string());
                        }
                        profiles.push(ent.file_name().to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    (best, profiles)
}

// ---------------------------------------------------------------------------
// 策略写入
// ---------------------------------------------------------------------------

fn ensure_edge_policy(ext_id: &str, update_url: &str, log_file: &Path) -> Result<String, String> {
    let existing = reg_enum_string_values(HKEY_LOCAL_MACHINE, EDGE_POLICY_KEY);
    let Some(next) = next_forcelist_value_name(&existing, ext_id) else {
        return Ok("policy-present".into());
    };
    let data = format!("{};{}", ext_id, update_url);
    reg_set_raw(
        HKEY_LOCAL_MACHINE,
        EDGE_POLICY_KEY,
        &next,
        REG_SZ,
        &reg_string_bytes(&data),
    )?;
    log(
        log_file,
        &format!("EXT Edge 策略已写入 HKLM\\{}\\{} = {}", EDGE_POLICY_KEY, next, data),
    );
    Ok("policy-written".into())
}

fn ensure_firefox_policy(ext_id: &str, install_url: &str, log_file: &Path) -> Result<String, String> {
    let existing = match reg_query_raw(HKEY_LOCAL_MACHINE, FIREFOX_POLICY_KEY, FIREFOX_POLICY_VALUE) {
        Some((kind, bytes)) => Some(decode_policy_text(kind, &bytes)?),
        None => None,
    };
    let merged = merge_firefox_policy(existing.as_deref(), install_url)?;
    match merged {
        FirefoxMerge::Conflict(msg) => {
            log(log_file, &format!("EXT Firefox 策略冲突：{}", msg));
            Ok("policy-conflict".into())
        }
        FirefoxMerge::Unchanged(_) => Ok("policy-present".into()),
        FirefoxMerge::Changed(json) => {
            reg_set_raw(
                HKEY_LOCAL_MACHINE,
                FIREFOX_POLICY_KEY,
                FIREFOX_POLICY_VALUE,
                REG_MULTI_SZ,
                &encode_multi_sz_one(&json),
            )?;
            log(
                log_file,
                &format!("EXT Firefox 策略已写入 HKLM\\{}\\{}（ExtensionSettings, REG_MULTI_SZ）", FIREFOX_POLICY_KEY, FIREFOX_POLICY_VALUE),
            );
            let _ = ext_id;
            Ok("policy-written".into())
        }
    }
}

fn entry_message(browser: &str, action: &str, installed: Option<&str>, wanted: &str) -> String {
    match action {
        "up-to-date" => format!("{} 扩展已是最新（{}）", browser, installed.unwrap_or(wanted)),
        "policy-written" => format!(
            "{} 扩展{}，已写入官方商店自动安装策略（重启 {} 后生效）",
            browser,
            match installed {
                Some(v) => format!("版本 {} 低于 {}", v, wanted),
                None => "未安装".to_string(),
            },
            browser
        ),
        "policy-present" => format!("{} 已配置自动安装策略，等待浏览器从商店更新", browser),
        "policy-conflict" => format!("{} 已有策略阻止本扩展安装，未修改（请检查管理员策略）", browser),
        "not-installed" => format!("未检测到 {}", browser),
        "not-in-store" => format!("{} 未上架 Chrome 应用商店，无法自动安装（仅支持 Edge / Firefox）", browser),
        _ => format!("{} 扩展配置失败", browser),
    }
}

/// 自举管理员阶段调用：检测并配置 Edge / Firefox 扩展。
pub fn apply_all(paths: &UserPaths, log_file: &Path) -> ExtensionsReport {
    let wanted = wanted_version().to_string();
    log(log_file, &format!("EXT 检测开始 wanted_version={}", wanted));

    // Edge
    let edge = if !edge_installed() {
        BrowserEntry {
            installed: false,
            extension_version: None,
            action: "not-installed".into(),
            message: entry_message("Edge", "not-installed", None, &wanted),
            profiles: Vec::new(),
        }
    } else {
        let (ver, profiles) = edge_installed_version(paths, EDGE_EXT_ID);
        let action = match &ver {
            Some(v) if !version_lt(v, &wanted) => "up-to-date".to_string(),
            _ => match ensure_edge_policy(EDGE_EXT_ID, EDGE_UPDATE_URL, log_file) {
                Ok(a) => a,
                Err(e) => {
                    log(log_file, &format!("EXT Edge 策略写入失败：{}", e));
                    "failed".into()
                }
            },
        };
        let msg = if action == "failed" {
            "Edge 自动安装策略写入失败（需要管理员权限）".to_string()
        } else {
            entry_message("Edge", &action, ver.as_deref(), &wanted)
        };
        BrowserEntry {
            installed: true,
            extension_version: ver,
            action,
            message: msg,
            profiles,
        }
    };

    // Firefox
    let firefox = if !firefox_installed() {
        BrowserEntry {
            installed: false,
            extension_version: None,
            action: "not-installed".into(),
            message: entry_message("Firefox", "not-installed", None, &wanted),
            profiles: Vec::new(),
        }
    } else {
        let (ver, profiles) = firefox_installed_version(paths, FIREFOX_EXT_ID);
        let action = match &ver {
            Some(v) if !version_lt(v, &wanted) => "up-to-date".to_string(),
            _ => match ensure_firefox_policy(FIREFOX_EXT_ID, FIREFOX_INSTALL_URL, log_file) {
                Ok(a) => a,
                Err(e) => {
                    log(log_file, &format!("EXT Firefox 策略写入失败：{}", e));
                    "failed".into()
                }
            },
        };
        let msg = if action == "failed" {
            "Firefox 自动安装策略写入失败（需要管理员权限）".to_string()
        } else {
            entry_message("Firefox", &action, ver.as_deref(), &wanted)
        };
        BrowserEntry {
            installed: true,
            extension_version: ver,
            action,
            message: msg,
            profiles,
        }
    };

    // Chrome：仅检测提示
    let chrome = if chrome_installed() {
        BrowserEntry {
            installed: true,
            extension_version: None,
            action: "not-in-store".into(),
            message: entry_message("Chrome", "not-in-store", None, &wanted),
            profiles: Vec::new(),
        }
    } else {
        BrowserEntry {
            installed: false,
            extension_version: None,
            action: "not-installed".into(),
            message: entry_message("Chrome", "not-installed", None, &wanted),
            profiles: Vec::new(),
        }
    };

    let report = ExtensionsReport {
        wanted_version: wanted,
        updated_at: now_ms(),
        edge,
        firefox,
        chrome,
    };
    log(
        log_file,
        &format!(
            "EXT 检测结束 edge={} firefox={} chrome={}",
            report.edge.action, report.firefox.action, report.chrome.action
        ),
    );
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_handles_numeric_segments() {
        assert!(version_lt("1.4.12", "1.4.14"));
        assert!(version_lt("1.4.9", "1.4.10"));
        assert!(!version_lt("1.4.14", "1.4.14"));
        assert!(!version_lt("1.5.0", "1.4.14"));
        assert!(version_lt("1.4", "1.4.1"));
        assert!(!version_lt("", "0.0.0"));
    }

    #[test]
    fn forcelist_value_names_never_overwrite_existing() {
        let existing = vec![
            ("1".to_string(), "abcdef;https://example.test/u".to_string()),
            ("3".to_string(), "ghijkl;https://example.test/u".to_string()),
        ];
        assert_eq!(next_forcelist_value_name(&existing, "nepmckd"), Some("2".to_string()));
        let with_ours = vec![("1".to_string(), format!("{};{}", EDGE_EXT_ID, EDGE_UPDATE_URL))];
        assert_eq!(next_forcelist_value_name(&with_ours, EDGE_EXT_ID), None);
        // 大小写不敏感，且带空白也不重复添加
        let upper = vec![("1".to_string(), format!(" {} ;x", EDGE_EXT_ID.to_uppercase()))];
        assert_eq!(next_forcelist_value_name(&upper, EDGE_EXT_ID), None);
    }

    #[test]
    fn firefox_policy_merge_preserves_other_settings() {
        let url = FIREFOX_INSTALL_URL;
        let (json, changed) = match merge_firefox_policy(None, url).unwrap() {
            FirefoxMerge::Changed(j) => (j, true),
            other => panic!("{:?}", other),
        };
        assert!(changed);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v[FIREFOX_EXT_ID]["installation_mode"], "normal_installed");
        assert_eq!(v[FIREFOX_EXT_ID]["install_url"], url);

        let existing = r#"{"*":{"installation_mode":"allowed"},"other@id":{"installation_mode":"blocked"}}"#;
        let merged = match merge_firefox_policy(Some(existing), url).unwrap() {
            FirefoxMerge::Changed(j) => j,
            other => panic!("{:?}", other),
        };
        let v: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(v["*"]["installation_mode"], "allowed");
        assert_eq!(v["other@id"]["installation_mode"], "blocked");
        assert_eq!(v[FIREFOX_EXT_ID]["installation_mode"], "normal_installed");

        let same = merge_firefox_policy(Some(&merged), url).unwrap();
        assert!(matches!(same, FirefoxMerge::Unchanged(_)));
    }

    #[test]
    fn firefox_policy_blocked_is_not_overridden() {
        let existing = format!(r#"{{"{}":{{"installation_mode":"blocked"}}}}"#, FIREFOX_EXT_ID);
        let got = merge_firefox_policy(Some(&existing), FIREFOX_INSTALL_URL).unwrap();
        assert!(matches!(got, FirefoxMerge::Conflict(_)));
    }

    #[test]
    fn firefox_policy_rejects_invalid_json() {
        assert!(merge_firefox_policy(Some("not-json"), FIREFOX_INSTALL_URL).is_err());
        assert!(merge_firefox_policy(Some("[1,2]"), FIREFOX_INSTALL_URL).is_err());
    }

    #[test]
    fn multi_sz_roundtrip() {
        let s = r#"{"a":{"installation_mode":"allowed"}}"#;
        let bytes = encode_multi_sz_one(s);
        assert_eq!(decode_policy_text(REG_MULTI_SZ, &bytes).unwrap(), s);
        let sz = reg_string_bytes(s);
        assert_eq!(decode_policy_text(REG_SZ, &sz).unwrap(), s);
    }
}
