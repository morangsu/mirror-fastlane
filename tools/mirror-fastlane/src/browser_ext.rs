//! 浏览器扩展集成：在管理员自举阶段或用户在配置窗口更改勾选后，检测本机
//! Edge / Firefox / Chrome 的各安装实例（含 scoop / Chocolatey 等包管理器安装，
//! 路径来自用户变量与系统变量）中「镜像快车道」是否已安装且不是最新。
//!
//! - 默认每个检测到的浏览器实例都勾选「自动安装/更新」；用户取消勾选后不再为
//!   它写入安装策略（若该类型所有实例都取消，还会移除本程序写入的策略），
//!   若该实例已安装扩展则提醒用户手动移除，该提醒可关闭并持久化在配置里。
//! - 同一浏览器按「可执行文件路径 + 配置文件（user data / profile）目录」识别；
//!   路径不同且配置目录不同视为不同浏览器实例，配置目录相同则共用一个条目。
//!
//! 现实边界（已核实）：
//! - Edge 在非域/非企业管理的个人 Windows 上，`ExtensionInstallForcelist` 只允许
//!   强制安装 Edge 加载项商店内的扩展（本扩展已上架），因此只写商店 ID + 商店
//!   update_url，不打包/不侧载 CRX。
//! - Firefox `ExtensionSettings` 的 `normal_installed` + AMO `latest.xpi` 需要
//!   `REG_MULTI_SZ` 单行 JSON（bug 1750233：REG_SZ 不被接受）。
//! - Chrome 未上架 Chrome 应用商店，无法用同样方式自动安装，只报告检测结果。
//! - 策略写入 HKLM 需要管理员；已有策略值一律保留，不覆盖其他扩展、不覆盖同 ID
//!   的既有 `blocked` 配置。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE,
    REG_EXPAND_SZ, REG_MULTI_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
};

use crate::config::{BrowserPrefs, Config};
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

const SYS_ENV_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
const USER_ENV_KEY: &str = r"Environment";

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

    /// 从环境变量快照取用户目录（自举提权时环境快照来自普通权限阶段，保证是原用户）
    pub fn from_env(env: &EnvSnapshot) -> Self {
        let cur = Self::current();
        Self {
            local_appdata: env
                .get_path("LOCALAPPDATA")
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(cur.local_appdata),
            appdata: env
                .get_path("APPDATA")
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(cur.appdata),
        }
    }
}

// ---------------------------------------------------------------------------
// 环境变量快照（系统变量 + 用户变量 + 当前进程）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct EnvSnapshot {
    vars: BTreeMap<String, String>,
}

impl EnvSnapshot {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars
            .get(&name.to_ascii_uppercase())
            .map(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
    }

    pub fn get_path(&self, name: &str) -> Option<PathBuf> {
        self.get(name)
            .map(|s| PathBuf::from(s.trim().trim_matches('"')))
            .filter(|p| !p.as_os_str().is_empty())
    }

    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.vars.insert(name.to_ascii_uppercase(), value.into());
    }

    /// 合并多组环境变量（后者覆盖前者），并展开 `%VAR%` 引用
    pub fn from_pairs<I: IntoIterator<Item = (String, String)>>(pairs: I) -> Self {
        let mut raw: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in pairs {
            raw.insert(k.to_ascii_uppercase(), v);
        }
        for _ in 0..4 {
            let prev = raw.clone();
            let mut changed = false;
            for (_, v) in raw.iter_mut() {
                if v.contains('%') {
                    let next = expand_with_map(v, &prev);
                    if &next != v {
                        *v = next;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        Self { vars: raw }
    }

    /// 读取 HKLM 系统变量 + HKCU 用户变量 + 当前进程环境（进程值优先）
    pub fn capture_local() -> Self {
        let mut pairs: Vec<(String, String)> = Vec::new();
        for (k, v) in reg_env_values(HKEY_LOCAL_MACHINE, SYS_ENV_KEY) {
            pairs.push((k, v));
        }
        for (k, v) in reg_env_values(HKEY_CURRENT_USER, USER_ENV_KEY) {
            pairs.push((k, v));
        }
        for (k, v) in std::env::vars() {
            pairs.push((k, v));
        }
        Self::from_pairs(pairs)
    }

    pub fn load_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let map: BTreeMap<String, String> =
            serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        Ok(Self::from_pairs(map.into_iter()))
    }

    pub fn save_file(&self, path: &Path) -> std::io::Result<()> {
        std::fs::write(path, serde_json::to_string(self).unwrap_or_default())
    }

    /// 从快照文件加载（提权阶段用普通权限阶段的快照）；文件缺失/损坏时回退本机捕获
    pub fn load_or_capture(file: Option<&Path>) -> Self {
        file.and_then(|p| Self::load_file(p).ok())
            .unwrap_or_else(Self::capture_local)
    }
}

/// 展开 `%NAME%`（大小写不敏感）；找不到的变量保持原样，与 cmd/Windows 行为一致
pub fn expand_with_map(raw: &str, vars: &BTreeMap<String, String>) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(rel) = chars[i + 1..].iter().position(|&c| c == '%') {
                let end = i + 1 + rel;
                let name: String = chars[i + 1..end].iter().collect();
                let valid = !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '(' || c == ')');
                if valid {
                    if let Some(val) = vars.get(&name.to_ascii_uppercase()) {
                        out.push_str(val);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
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

/// Edge ExtensionInstallForcelist 的某个值是否指向本扩展（值形如 `extID;update_url`）
pub fn edge_forcelist_is_ours(data: &str, ext_id: &str) -> bool {
    data.split(';')
        .next()
        .map(|s| s.trim().eq_ignore_ascii_case(ext_id))
        .unwrap_or(false)
}

/// Edge ExtensionInstallForcelist 的值里是否已有本扩展 ID；若有返回 None，
/// 否则返回下一个可用的数字值名（从 1 开始，不覆盖已有项）。
pub fn next_forcelist_value_name(existing: &[(String, String)], ext_id: &str) -> Option<String> {
    let mut used = Vec::new();
    for (name, data) in existing {
        if edge_forcelist_is_ours(data, ext_id) {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirefoxRemove {
    Absent,
    Removed(String),
    Cleared,
    /// 管理员策略把本扩展设为 blocked：不擅自移除
    Conflict,
}

/// 从 ExtensionSettings 中移除本扩展（保留其他扩展与全局设置）；只移除
/// `normal_installed`/`force_installed` 等非 blocked 项。
pub fn firefox_policy_remove(existing: Option<&str>, ext_id: &str) -> Result<FirefoxRemove, String> {
    let raw = existing.unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(FirefoxRemove::Absent);
    }
    let mut root: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("现有 ExtensionSettings 不是合法 JSON：{}", e))?;
    let Some(obj) = root.as_object_mut() else {
        return Err("现有 ExtensionSettings 不是 JSON 对象".into());
    };
    let Some(entry) = obj.get(ext_id) else {
        return Ok(FirefoxRemove::Absent);
    };
    if entry.get("installation_mode").and_then(|v| v.as_str()) == Some("blocked") {
        return Ok(FirefoxRemove::Conflict);
    }
    obj.remove(ext_id);
    if obj.is_empty() {
        Ok(FirefoxRemove::Cleared)
    } else {
        Ok(FirefoxRemove::Removed(root.to_string()))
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
        // 注册表值理论上可被本地程序写得很大；设 1 MiB 上限，避免异常值导致大分配
        if len as usize > 1024 * 1024 {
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

/// 读取某环境变量键（HKLM/HKCU Environment）下的 REG_SZ / REG_EXPAND_SZ 值（未展开）
fn reg_env_values(root: HKEY, sub: &str) -> Vec<(String, String)> {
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
                    if let Ok(text) = decode_policy_text(kind, &bytes) {
                        out.push((name, text));
                    }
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

fn reg_delete_value(root: HKEY, sub: &str, name: &str) -> Result<(), String> {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, wide(sub).as_ptr(), 0, KEY_READ_WRITE_64, &mut key) != 0 {
            return Err(format!("无法打开注册表键 HKLM\\{}", sub));
        }
        let rc = RegDeleteValueW(key, wide(name).as_ptr());
        RegCloseKey(key);
        if rc == 0 || rc == 2 {
            Ok(())
        } else {
            Err(format!("删除注册表值 HKLM\\{}\\{} 失败（错误码 {}）", sub, name, rc))
        }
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
// 浏览器实例发现（环境变量 + 标准路径 + 包管理器 + 注册表 App Paths）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BrowserKind {
    Edge,
    Firefox,
    Chrome,
}

impl BrowserKind {
    pub const ALL: [BrowserKind; 3] = [Self::Edge, Self::Firefox, Self::Chrome];

    pub fn id(self) -> &'static str {
        match self {
            Self::Edge => "edge",
            Self::Firefox => "firefox",
            Self::Chrome => "chrome",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Edge => "Edge",
            Self::Firefox => "Firefox",
            Self::Chrome => "Chrome",
        }
    }

    pub fn exe_name(self) -> &'static str {
        match self {
            Self::Edge => "msedge.exe",
            Self::Firefox => "firefox.exe",
            Self::Chrome => "chrome.exe",
        }
    }

    pub fn can_install(self) -> bool {
        !matches!(self, Self::Chrome)
    }

    fn from_exe_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "msedge.exe" => Some(Self::Edge),
            "firefox.exe" => Some(Self::Firefox),
            "chrome.exe" => Some(Self::Chrome),
            _ => None,
        }
    }
}

pub fn source_label(source: &str) -> &'static str {
    match source {
        "registry" => "注册表登记",
        "scoop" => "Scoop（用户）",
        "scoop-global" => "Scoop（全局）",
        "chocolatey" => "Chocolatey",
        _ => "标准安装",
    }
}

#[derive(Debug, Clone)]
pub struct DetectedInstance {
    pub key: String,
    pub kind: BrowserKind,
    pub name: String,
    pub label: String,
    pub source: String,
    pub source_label: String,
    pub exe: String,
    pub profile: String,
    pub portable_profile: bool,
}

fn clean_display(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix("\\\\?\\").unwrap_or(&s);
    s.trim_end_matches('\\').to_string()
}

fn norm_key_path(p: &Path) -> String {
    clean_display(p).to_ascii_lowercase()
}

fn clean_existing(p: &Path) -> PathBuf {
    match std::fs::canonicalize(p) {
        Ok(c) => {
            let s = c.to_string_lossy().to_string();
            PathBuf::from(s.strip_prefix("\\\\?\\").unwrap_or(&s).to_string())
        }
        Err(_) => p.to_path_buf(),
    }
}

fn add_candidate(
    out: &mut Vec<(BrowserKind, PathBuf, String)>,
    kind: BrowserKind,
    path: PathBuf,
    source: &str,
) {
    if path.is_file() {
        out.push((kind, path, source.to_string()));
    }
}

fn scan_scoop_root(root: &Path, source: &str, out: &mut Vec<(BrowserKind, PathBuf, String)>) {
    let apps = root.join("apps");
    let Ok(rd) = std::fs::read_dir(&apps) else {
        return;
    };
    let mut app_dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    app_dirs.sort();
    for app in app_dirs {
        let current = app.join("current");
        if !current.is_dir() {
            continue;
        }
        for kind in BrowserKind::ALL {
            add_candidate(out, kind, current.join(kind.exe_name()), source);
        }
        // 一层子目录：current\bin\<exe> / current\<subdir>\<exe>
        if let Ok(sub) = std::fs::read_dir(&current) {
            for e in sub.flatten() {
                let p = e.path();
                if p.is_dir() {
                    for kind in BrowserKind::ALL {
                        add_candidate(out, kind, p.join(kind.exe_name()), source);
                    }
                }
            }
        }
    }
}

fn scan_exe_depth(
    dir: &Path,
    depth: usize,
    source: &str,
    out: &mut Vec<(BrowserKind, PathBuf, String)>,
) {
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_file() {
            if let Some(kind) = BrowserKind::from_exe_name(&e.file_name().to_string_lossy()) {
                add_candidate(out, kind, p, source);
            }
        } else if p.is_dir() {
            scan_exe_depth(&p, depth - 1, source, out);
        }
    }
}

fn scan_chocolatey_root(root: &Path, out: &mut Vec<(BrowserKind, PathBuf, String)>) {
    let bin = root.join("bin");
    for kind in BrowserKind::ALL {
        add_candidate(out, kind, bin.join(kind.exe_name()), "chocolatey");
    }
    let lib = root.join("lib");
    let Ok(rd) = std::fs::read_dir(&lib) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        if !(name.contains("firefox")
            || name.contains("chrome")
            || name.contains("edge")
            || name.contains("chromium"))
        {
            continue;
        }
        scan_exe_depth(&e.path().join("tools"), 2, "chocolatey", out);
    }
}

fn collect_candidates(
    env: &EnvSnapshot,
    extra: &[(PathBuf, String)],
) -> Vec<(BrowserKind, PathBuf, String)> {
    let mut out: Vec<(BrowserKind, PathBuf, String)> = Vec::new();

    // 1) 标准安装位置（Program Files / LocalAppData）
    for kind in BrowserKind::ALL {
        let rel: &[&str] = match kind {
            BrowserKind::Edge => &["Microsoft", "Edge", "Application", "msedge.exe"],
            BrowserKind::Firefox => &["Mozilla Firefox", "firefox.exe"],
            BrowserKind::Chrome => &["Google", "Chrome", "Application", "chrome.exe"],
        };
        for var in ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"] {
            if let Some(base) = env.get_path(var) {
                let mut p = base;
                for seg in rel {
                    p = p.join(seg);
                }
                add_candidate(&mut out, kind, p, "standard");
            }
        }
    }

    // 2) 包管理器：路径来自用户变量与系统变量（SCOOP / SCOOP_GLOBAL / ChocolateyInstall）
    for (var, source) in [("SCOOP", "scoop"), ("SCOOP_GLOBAL", "scoop-global")] {
        if let Some(root) = env.get_path(var) {
            scan_scoop_root(&root, source, &mut out);
        }
    }
    if let Some(root) = env.get_path("CHOCOLATEYINSTALL") {
        scan_chocolatey_root(&root, &mut out);
    }

    // 3) 注册表 App Paths 登记的浏览器（调用方扫描后传入；测试传空避免受本机影响）
    for (p, source) in extra {
        if let Some(kind) = p
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(BrowserKind::from_exe_name)
        {
            add_candidate(&mut out, kind, p.clone(), source);
        }
    }
    out
}

fn is_chromium_user_data(dir: &Path) -> bool {
    dir.join("Default").is_dir() || dir.join("Profile 1").is_dir() || dir.join("Local State").is_file()
}

fn chromium_profile_root(kind: BrowserKind, exe: &Path, paths: &UserPaths) -> (PathBuf, bool) {
    let exe_dir = exe.parent().unwrap_or_else(|| Path::new(""));
    let cands = [
        exe_dir.join("User Data"),
        exe_dir.join("..").join("User Data"),
        exe_dir.join("..").join("..").join("User Data"),
        exe_dir.join("..").join("..").join("Data").join("profile"),
    ];
    for c in &cands {
        if is_chromium_user_data(c) {
            return (clean_existing(c), true);
        }
    }
    let std_root = match kind {
        BrowserKind::Edge => paths
            .local_appdata
            .join("Microsoft")
            .join("Edge")
            .join("User Data"),
        BrowserKind::Chrome => paths
            .local_appdata
            .join("Google")
            .join("Chrome")
            .join("User Data"),
        BrowserKind::Firefox => PathBuf::new(),
    };
    (std_root, false)
}

fn is_firefox_profile_dir(dir: &Path) -> bool {
    dir.join("prefs.js").is_file()
        || dir.join("profiles.ini").is_file()
        || dir.join("extensions.json").is_file()
        || dir.join("compatibility.ini").is_file()
}

fn firefox_profile_root(exe: &Path, paths: &UserPaths) -> (PathBuf, bool) {
    let exe_dir = exe.parent().unwrap_or_else(|| Path::new(""));
    let mut cands: Vec<PathBuf> = vec![
        exe_dir.join("profile"),
        exe_dir.join("..").join("profile"),
        exe_dir.join("..").join("..").join("profile"),
        exe_dir.join("..").join("..").join("Data").join("profile"),
    ];
    // Scoop 持久化配置：<scoop>\apps\<pkg>\current\<exe> -> <scoop>\persist\<pkg>\profile
    for anc in exe.ancestors() {
        if anc
            .file_name()
            .map(|n| n.to_string_lossy().eq_ignore_ascii_case("apps"))
            .unwrap_or(false)
        {
            if let Some(root) = anc.parent() {
                if let Ok(rel) = exe.strip_prefix(anc) {
                    if let Some(pkg) = rel.components().next() {
                        let pkg = pkg.as_os_str().to_string_lossy().to_string();
                        cands.push(root.join("persist").join(&pkg).join("profile"));
                        cands.push(root.join("persist").join(&pkg).join("data").join("profile"));
                    }
                }
            }
            break;
        }
    }
    for c in &cands {
        if is_firefox_profile_dir(c) {
            return (clean_existing(c), true);
        }
    }
    (paths.appdata.join("Mozilla").join("Firefox"), false)
}

pub fn discover_instances(
    env: &EnvSnapshot,
    paths: &UserPaths,
    extra: &[(PathBuf, String)],
) -> Vec<DetectedInstance> {
    let cands = collect_candidates(env, extra);
    let mut order: Vec<(BrowserKind, String)> = Vec::new();
    let mut map: BTreeMap<(BrowserKind, String), DetectedInstance> = BTreeMap::new();
    for (kind, exe, source) in cands {
        let (profile, portable) = match kind {
            BrowserKind::Firefox => firefox_profile_root(&exe, paths),
            _ => chromium_profile_root(kind, &exe, paths),
        };
        let pkey = norm_key_path(&profile);
        let dedupe = (kind, pkey);
        if map.contains_key(&dedupe) {
            continue;
        }
        let exe_s = clean_display(&exe);
        let profile_s = clean_display(&profile);
        // 身份以「浏览器类型 + 配置文件目录」为准：配置目录相同视为同一浏览器（合并），
        // 配置目录不同（通常也对应不同安装路径）则视为不同浏览器；安装路径变化不丢偏好。
        let key_src = format!("{}|{}", kind.id(), profile_s.to_ascii_lowercase());
        let key = format!("{}-{:016x}", kind.id(), crate::bolt::fnv64a(key_src.as_bytes()));
        let src_label = source_label(&source).to_string();
        let inst = DetectedInstance {
            key,
            kind,
            name: kind.name().to_string(),
            label: format!("{} · {}", kind.name(), src_label),
            source,
            source_label: src_label,
            exe: exe_s,
            profile: profile_s,
            portable_profile: portable,
        };
        order.push(dedupe.clone());
        map.insert(dedupe, inst);
    }
    let mut out: Vec<DetectedInstance> = order.into_iter().filter_map(|k| map.remove(&k)).collect();
    // 同名标签（同类型、同来源但不同配置目录）附加 key 尾缀以便区分
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for i in &out {
        *counts.entry(i.label.clone()).or_insert(0) += 1;
    }
    for i in out.iter_mut() {
        if counts.get(&i.label).copied().unwrap_or(0) > 1 {
            let tail: String = i
                .key
                .chars()
                .rev()
                .take(4)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            i.label = format!("{} #{}", i.label, tail);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 扩展版本检测（按实例的配置文件目录）
// ---------------------------------------------------------------------------

fn chromium_extension_in_profile(root: &Path, profile: &str, ext_id: &str) -> Option<String> {
    let dir = root.join(profile);
    let mut found: Option<String> = None;
    for file in ["Secure Preferences", "Preferences"] {
        let Ok(text) = std::fs::read_to_string(dir.join(file)) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(ver) = v
            .get("extensions")
            .and_then(|e| e.get("settings"))
            .and_then(|s| s.get(ext_id))
            .and_then(|e| e.get("manifest"))
            .and_then(|m| m.get("version"))
            .and_then(|x| x.as_str())
        {
            let ver = ver.trim();
            if !ver.is_empty() && found.as_deref().map(|b| version_lt(b, ver)).unwrap_or(true) {
                found = Some(ver.to_string());
            }
        }
    }
    if found.is_some() {
        return found;
    }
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
            if found.as_deref().map(|b| version_lt(b, &ver)).unwrap_or(true) {
                found = Some(ver);
            }
        }
    }
    found
}

fn chromium_extension_version(
    profile_root: &Path,
    ext_id: &str,
) -> (Option<String>, Vec<String>) {
    let mut best: Option<String> = None;
    let mut profiles: Vec<String> = Vec::new();
    let Ok(rd) = std::fs::read_dir(profile_root) else {
        return (best, profiles);
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let name = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("Extensions") || name.eq_ignore_ascii_case("Local Storage") {
            continue;
        }
        if let Some(ver) = chromium_extension_in_profile(profile_root, &name, ext_id) {
            profiles.push(name);
            if best.as_deref().map(|b| version_lt(b, &ver)).unwrap_or(true) {
                best = Some(ver);
            }
        }
    }
    (best, profiles)
}

fn firefox_ext_in_profile(
    dir: &Path,
    name: &str,
    ext_id: &str,
    best: &mut Option<String>,
    profiles: &mut Vec<String>,
) {
    let Ok(text) = std::fs::read_to_string(dir.join("extensions.json")) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(addons) = v.get("addons").and_then(|a| a.as_array()) else {
        return;
    };
    for a in addons {
        if a.get("id").and_then(|x| x.as_str()) == Some(ext_id) {
            if let Some(ver) = a.get("version").and_then(|x| x.as_str()) {
                let ver = ver.trim();
                if !ver.is_empty() {
                    if best.as_deref().map(|b| version_lt(b, ver)).unwrap_or(true) {
                        *best = Some(ver.to_string());
                    }
                    if !profiles.iter().any(|p| p == name) {
                        profiles.push(name.to_string());
                    }
                }
            }
        }
    }
}

fn firefox_extension_version(profile_root: &Path, ext_id: &str) -> (Option<String>, Vec<String>) {
    let mut best: Option<String> = None;
    let mut profiles: Vec<String> = Vec::new();
    // 1) 便携配置：profile_root 本身就是 profile 目录
    if profile_root.join("extensions.json").is_file() {
        let name = profile_root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "profile".into());
        firefox_ext_in_profile(profile_root, &name, ext_id, &mut best, &mut profiles);
    }
    // 2) 标准配置：profile_root\Profiles\<profile>\extensions.json
    let profiles_dir = profile_root.join("Profiles");
    if let Ok(rd) = std::fs::read_dir(&profiles_dir) {
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let name = dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            firefox_ext_in_profile(&dir, &name, ext_id, &mut best, &mut profiles);
        }
    }
    // 3) 兜底：profile_root 直接下的 profile 目录
    if let Ok(rd) = std::fs::read_dir(profile_root) {
        for e in rd.flatten() {
            let dir = e.path();
            if dir.is_dir() && dir.join("extensions.json").is_file() {
                let name = e.file_name().to_string_lossy().to_string();
                if !profiles.iter().any(|p| p == &name) {
                    firefox_ext_in_profile(&dir, &name, ext_id, &mut best, &mut profiles);
                }
            }
        }
    }
    (best, profiles)
}

fn registry_app_path_exe() -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for kind in BrowserKind::ALL {
        let sub = format!(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{}",
            kind.exe_name()
        );
        for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            if let Some((k, b)) = reg_query_raw(root, &sub, "") {
                if let Ok(text) = decode_policy_text(k, &b) {
                    let p = PathBuf::from(text.trim().trim_matches('"'));
                    if p.is_file() {
                        out.push((p, "registry".to_string()));
                        break;
                    }
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
struct ScannedInstance {
    det: DetectedInstance,
    ext_version: Option<String>,
    ext_profiles: Vec<String>,
}

fn scan_all(
    env: &EnvSnapshot,
    paths: &UserPaths,
    extra: &[(PathBuf, String)],
) -> Vec<ScannedInstance> {
    discover_instances(env, paths, extra)
        .into_iter()
        .map(|det| {
            let (ver, profiles) = match det.kind {
                BrowserKind::Edge => {
                    chromium_extension_version(Path::new(&det.profile), EDGE_EXT_ID)
                }
                BrowserKind::Firefox => {
                    firefox_extension_version(Path::new(&det.profile), FIREFOX_EXT_ID)
                }
                BrowserKind::Chrome => (None, Vec::new()),
            };
            ScannedInstance {
                det,
                ext_version: ver,
                ext_profiles: profiles,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 结果结构（extensions-status.json 与 GET /browsers 共用）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserInstanceEntry {
    pub key: String,
    pub kind: String,
    pub name: String,
    pub label: String,
    pub source: String,
    pub source_label: String,
    pub exe: String,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_version: Option<String>,
    pub enabled: bool,
    pub reminder_dismissed: bool,
    pub can_install: bool,
    pub needs_manual_remove: bool,
    /// up-to-date / needs-install / disabled / disabled-installed / not-in-store /
    /// policy-written / policy-present / policy-conflict / policy-removed / policy-absent / failed
    pub action: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionsReport {
    pub wanted_version: String,
    pub updated_at: i64,
    pub instances: Vec<BrowserInstanceEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn entry_of(
    s: &ScannedInstance,
    enabled: bool,
    dismissed: bool,
    needs_manual_remove: bool,
    action: &str,
    message: String,
) -> BrowserInstanceEntry {
    BrowserInstanceEntry {
        key: s.det.key.clone(),
        kind: s.det.kind.id().to_string(),
        name: s.det.name.clone(),
        label: s.det.label.clone(),
        source: s.det.source.clone(),
        source_label: s.det.source_label.clone(),
        exe: s.det.exe.clone(),
        profile: s.det.profile.clone(),
        extension_version: s.ext_version.clone(),
        enabled,
        reminder_dismissed: dismissed,
        can_install: s.det.kind.can_install(),
        needs_manual_remove,
        action: action.to_string(),
        message,
        profiles: s.ext_profiles.clone(),
    }
}

fn up_to_date_message(name: &str, v: &str) -> String {
    format!("{} 扩展已是最新（{}）", name, v)
}

fn view_enabled_status(v: Option<&str>, wanted: &str) -> (String, String) {
    match v {
        Some(v) if !version_lt(v, wanted) => ("up-to-date".into(), format!("已安装 v{}（已是最新）", v)),
        Some(v) => (
            "needs-install".into(),
            format!("已安装 v{}（低于最新 v{}），勾选后将自动更新", v, wanted),
        ),
        None => ("needs-install".into(), "未安装；勾选后将自动安装".into()),
    }
}

fn disabled_status(v: Option<&str>, dismissed: bool) -> (String, String, bool) {
    match v {
        Some(v) if !dismissed => (
            "disabled-installed".into(),
            format!("已取消自动安装；检测到已安装 v{}，请手动移除", v),
            true,
        ),
        Some(v) => (
            "disabled-installed".into(),
            format!("已取消自动安装（已安装 v{}）", v),
            false,
        ),
        None => ("disabled".into(), "已取消自动安装（不会写入安装策略）".into(), false),
    }
}

fn policy_message(name: &str, action: &str, installed: Option<&str>, wanted: &str) -> String {
    match action {
        "policy-written" => format!(
            "{} 扩展{}，已写入官方商店自动安装策略（重启 {} 后生效）",
            name,
            match installed {
                Some(v) => format!("版本 {} 低于 {}", v, wanted),
                None => "未安装".to_string(),
            },
            name
        ),
        "policy-present" => format!("{} 已配置自动安装策略，等待浏览器从商店更新", name),
        "policy-conflict" => format!("{} 已有策略阻止本扩展安装，未修改（请检查管理员策略）", name),
        "policy-removed" => format!("{} 已按设置移除本程序写入的自动安装策略", name),
        "policy-absent" => format!("{} 未发现本程序写入的自动安装策略", name),
        "up-to-date" => format!("{} 扩展已是最新", name),
        _ => format!("{} 扩展策略写入失败（需要管理员权限或注册表被锁定）", name),
    }
}

fn policy_for_kind(kind: BrowserKind, log_file: &Path) -> Result<String, String> {
    match kind {
        BrowserKind::Edge => ensure_edge_policy(EDGE_EXT_ID, EDGE_UPDATE_URL, log_file),
        BrowserKind::Firefox => ensure_firefox_policy(FIREFOX_EXT_ID, FIREFOX_INSTALL_URL, log_file),
        BrowserKind::Chrome => Ok("not-in-store".into()),
    }
}

fn remove_policy_for_kind(kind: BrowserKind, log_file: &Path) -> Result<String, String> {
    match kind {
        BrowserKind::Edge => remove_edge_policy(EDGE_EXT_ID, log_file),
        BrowserKind::Firefox => remove_firefox_policy(FIREFOX_EXT_ID, log_file),
        BrowserKind::Chrome => Ok("policy-absent".into()),
    }
}

// ---------------------------------------------------------------------------
// 策略写入/移除（注册表）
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

fn remove_edge_policy(ext_id: &str, log_file: &Path) -> Result<String, String> {
    let existing = reg_enum_string_values(HKEY_LOCAL_MACHINE, EDGE_POLICY_KEY);
    let names: Vec<String> = existing
        .iter()
        .filter(|(_, data)| edge_forcelist_is_ours(data, ext_id))
        .map(|(name, _)| name.clone())
        .collect();
    if names.is_empty() {
        return Ok("policy-absent".into());
    }
    for name in &names {
        reg_delete_value(HKEY_LOCAL_MACHINE, EDGE_POLICY_KEY, name)?;
    }
    log(
        log_file,
        &format!("EXT Edge 已移除本程序写入的自动安装策略值：{}", names.join(", ")),
    );
    Ok("policy-removed".into())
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
                &format!(
                    "EXT Firefox 策略已写入 HKLM\\{}\\{}（ExtensionSettings, REG_MULTI_SZ）",
                    FIREFOX_POLICY_KEY, FIREFOX_POLICY_VALUE
                ),
            );
            let _ = ext_id;
            Ok("policy-written".into())
        }
    }
}

fn remove_firefox_policy(ext_id: &str, log_file: &Path) -> Result<String, String> {
    let existing = match reg_query_raw(HKEY_LOCAL_MACHINE, FIREFOX_POLICY_KEY, FIREFOX_POLICY_VALUE) {
        Some((kind, bytes)) => Some(decode_policy_text(kind, &bytes)?),
        None => None,
    };
    match firefox_policy_remove(existing.as_deref(), ext_id)? {
        FirefoxRemove::Absent => Ok("policy-absent".into()),
        FirefoxRemove::Conflict => {
            log(log_file, "EXT Firefox 策略把本扩展设为 blocked，未修改");
            Ok("policy-conflict".into())
        }
        FirefoxRemove::Removed(json) => {
            reg_set_raw(
                HKEY_LOCAL_MACHINE,
                FIREFOX_POLICY_KEY,
                FIREFOX_POLICY_VALUE,
                REG_MULTI_SZ,
                &encode_multi_sz_one(&json),
            )?;
            log(
                log_file,
                &format!(
                    "EXT Firefox 已移除本扩展的安装策略项（保留其他设置）HKLM\\{}\\{}",
                    FIREFOX_POLICY_KEY, FIREFOX_POLICY_VALUE
                ),
            );
            Ok("policy-removed".into())
        }
        FirefoxRemove::Cleared => {
            reg_delete_value(HKEY_LOCAL_MACHINE, FIREFOX_POLICY_KEY, FIREFOX_POLICY_VALUE)?;
            log(
                log_file,
                &format!(
                    "EXT Firefox 已删除空的 ExtensionSettings 策略值 HKLM\\{}\\{}",
                    FIREFOX_POLICY_KEY, FIREFOX_POLICY_VALUE
                ),
            );
            Ok("policy-removed".into())
        }
    }
}

// ---------------------------------------------------------------------------
// 只读视图（供配置窗口 / CLI 查看）与执行（写入/移除策略）
// ---------------------------------------------------------------------------

pub fn inspect_with(
    cfg: &Config,
    env: &EnvSnapshot,
    paths: &UserPaths,
    extra: &[(PathBuf, String)],
) -> ExtensionsReport {
    let wanted = wanted_version().to_string();
    let prefs: &BrowserPrefs = &cfg.browser_prefs;
    let scanned = scan_all(env, paths, extra);
    let mut instances = Vec::new();
    for s in &scanned {
        let dismissed = prefs.dismissed(&s.det.key);
        if s.det.kind == BrowserKind::Chrome {
            instances.push(entry_of(
                s,
                false,
                dismissed,
                false,
                "not-in-store",
                "未上架 Chrome 应用商店，无法自动安装（可在开发者模式手动加载扩展）".into(),
            ));
            continue;
        }
        let enabled = prefs.enabled(&s.det.key);
        if enabled {
            let (action, message) = view_enabled_status(s.ext_version.as_deref(), &wanted);
            instances.push(entry_of(s, true, dismissed, false, &action, message));
        } else {
            let (action, message, remind) = disabled_status(s.ext_version.as_deref(), dismissed);
            instances.push(entry_of(s, false, dismissed, remind, &action, message));
        }
    }
    ExtensionsReport {
        wanted_version: wanted,
        updated_at: now_ms(),
        instances,
        notes: Vec::new(),
    }
}

pub fn inspect_browsers(cfg: &Config) -> ExtensionsReport {
    let env = EnvSnapshot::capture_local();
    let paths = UserPaths::current();
    inspect_with(cfg, &env, &paths, &registry_app_path_exe())
}

/// 用环境快照文件（或本机捕获）做只读检测，供 CLI `--dump-browsers` 在服务离线时用
pub fn inspect_from_env(cfg: &Config, env_file: Option<&Path>) -> ExtensionsReport {
    let env = EnvSnapshot::load_or_capture(env_file);
    let paths = UserPaths::from_env(&env);
    inspect_with(cfg, &env, &paths, &registry_app_path_exe())
}

pub fn apply_with(
    cfg: &Config,
    env: &EnvSnapshot,
    paths: &UserPaths,
    extra: &[(PathBuf, String)],
    log_file: &Path,
) -> ExtensionsReport {
    let wanted = wanted_version().to_string();
    let prefs: &BrowserPrefs = &cfg.browser_prefs;
    let scanned = scan_all(env, paths, extra);
    let mut slots: Vec<Option<BrowserInstanceEntry>> = vec![None; scanned.len()];
    let mut notes: Vec<String> = Vec::new();

    for kind in BrowserKind::ALL {
        let idxs: Vec<usize> = scanned
            .iter()
            .enumerate()
            .filter(|(_, s)| s.det.kind == kind)
            .map(|(i, _)| i)
            .collect();
        if idxs.is_empty() {
            continue;
        }
        if kind == BrowserKind::Chrome {
            for &i in &idxs {
                let s = &scanned[i];
                let dismissed = prefs.dismissed(&s.det.key);
                slots[i] = Some(entry_of(
                    s,
                    false,
                    dismissed,
                    false,
                    "not-in-store",
                    "未上架 Chrome 应用商店，无法自动安装（可在开发者模式手动加载扩展）".into(),
                ));
            }
            continue;
        }
        let any_enabled = idxs.iter().any(|&i| prefs.enabled(&scanned[i].det.key));
        if any_enabled {
            let need_install = idxs.iter().any(|&i| {
                prefs.enabled(&scanned[i].det.key)
                    && scanned[i]
                        .ext_version
                        .as_deref()
                        .map(|v| version_lt(v, &wanted))
                        .unwrap_or(true)
            });
            let mut policy_action = String::new();
            if need_install {
                policy_action = match policy_for_kind(kind, log_file) {
                    Ok(a) => a,
                    Err(e) => {
                        log(log_file, &format!("EXT {} 策略写入失败：{}", kind.name(), e));
                        "failed".to_string()
                    }
                };
                notes.push(format!("{}：{}", kind.name(), policy_action));
            }
            for &i in &idxs {
                let s = &scanned[i];
                let enabled = prefs.enabled(&s.det.key);
                let dismissed = prefs.dismissed(&s.det.key);
                if enabled {
                    let up_to_date = s
                        .ext_version
                        .as_deref()
                        .map(|v| !version_lt(v, &wanted))
                        .unwrap_or(false);
                    if up_to_date {
                        let msg = up_to_date_message(kind.name(), s.ext_version.as_deref().unwrap_or(""));
                        slots[i] = Some(entry_of(s, true, dismissed, false, "up-to-date", msg));
                    } else {
                        let action = if policy_action == "failed" {
                            "failed"
                        } else {
                            policy_action.as_str()
                        };
                        let msg = policy_message(kind.name(), action, s.ext_version.as_deref(), &wanted);
                        slots[i] = Some(entry_of(s, true, dismissed, false, action, msg));
                    }
                } else {
                    let (mut action, mut msg, remind) =
                        disabled_status(s.ext_version.as_deref(), dismissed);
                    let mut remind = remind;
                    // 同类型还有已勾选实例：策略为该浏览器全局生效，可能仍会安装/更新
                    if need_install && matches!(policy_action.as_str(), "policy-written" | "policy-present") {
                        action = if s.ext_version.is_some() { "disabled-installed".into() } else { "disabled".into() };
                        if !dismissed {
                            msg.push_str("；注意：同类型另有已勾选实例，浏览器策略全局生效，该实例可能仍会安装/更新扩展");
                            if s.ext_version.is_some() {
                                remind = true;
                            }
                        }
                    }
                    slots[i] = Some(entry_of(s, false, dismissed, remind, &action, msg));
                }
            }
        } else {
            // 该类型所有实例都被取消：移除本程序写入的策略
            let rm_action = match remove_policy_for_kind(kind, log_file) {
                Ok(a) => a,
                Err(e) => {
                    log(log_file, &format!("EXT {} 移除策略失败：{}", kind.name(), e));
                    "failed".to_string()
                }
            };
            if rm_action == "policy-removed" {
                notes.push(format!("{}：已移除自动安装策略", kind.name()));
            }
            for &i in &idxs {
                let s = &scanned[i];
                let dismissed = prefs.dismissed(&s.det.key);
                let (action, mut msg, remind) = disabled_status(s.ext_version.as_deref(), dismissed);
                if rm_action == "failed" {
                    msg.push_str("；移除安装策略失败（需要管理员权限）");
                }
                slots[i] = Some(entry_of(s, false, dismissed, remind, &action, msg));
            }
        }
    }

    let instances: Vec<BrowserInstanceEntry> = slots.into_iter().flatten().collect();
    let summary: Vec<String> = instances
        .iter()
        .map(|i| format!("{}={}", i.kind, i.action))
        .collect();
    log(
        log_file,
        &format!("EXT 检测结束 wanted={} {}", wanted, summary.join(" ")),
    );
    ExtensionsReport {
        wanted_version: wanted,
        updated_at: now_ms(),
        instances,
        notes,
    }
}

pub fn apply_all(
    cfg: &Config,
    env: &EnvSnapshot,
    paths: &UserPaths,
    log_file: &Path,
) -> ExtensionsReport {
    apply_with(cfg, env, paths, &registry_app_path_exe(), log_file)
}

pub fn apply_from_env(cfg: &Config, env: &EnvSnapshot, log_file: &Path) -> ExtensionsReport {
    let paths = UserPaths::from_env(env);
    apply_all(cfg, env, &paths, log_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mfl_bext_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &Path) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, b"MZ").unwrap();
    }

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
        assert!(edge_forcelist_is_ours(&format!("{};x", EDGE_EXT_ID), EDGE_EXT_ID));
        assert!(!edge_forcelist_is_ours("other;x", EDGE_EXT_ID));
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
    fn firefox_policy_remove_only_our_entry() {
        let existing = format!(
            r#"{{"*":{{"installation_mode":"allowed"}},"other@id":{{"installation_mode":"blocked"}},"{}":{{"installation_mode":"normal_installed","install_url":"u"}}}}"#,
            FIREFOX_EXT_ID
        );
        match firefox_policy_remove(Some(&existing), FIREFOX_EXT_ID).unwrap() {
            FirefoxRemove::Removed(j) => {
                let v: serde_json::Value = serde_json::from_str(&j).unwrap();
                assert!(v.get(FIREFOX_EXT_ID).is_none());
                assert_eq!(v["*"]["installation_mode"], "allowed");
                assert_eq!(v["other@id"]["installation_mode"], "blocked");
            }
            other => panic!("{:?}", other),
        }
        let only_ours = format!(r#"{{"{}":{{"installation_mode":"normal_installed"}}}}"#, FIREFOX_EXT_ID);
        assert_eq!(firefox_policy_remove(Some(&only_ours), FIREFOX_EXT_ID).unwrap(), FirefoxRemove::Cleared);
        assert_eq!(firefox_policy_remove(None, FIREFOX_EXT_ID).unwrap(), FirefoxRemove::Absent);
        let blocked = format!(r#"{{"{}":{{"installation_mode":"blocked"}}}}"#, FIREFOX_EXT_ID);
        assert_eq!(firefox_policy_remove(Some(&blocked), FIREFOX_EXT_ID).unwrap(), FirefoxRemove::Conflict);
        assert!(firefox_policy_remove(Some("not-json"), FIREFOX_EXT_ID).is_err());
    }

    #[test]
    fn multi_sz_roundtrip() {
        let s = r#"{"a":{"installation_mode":"allowed"}}"#;
        let bytes = encode_multi_sz_one(s);
        assert_eq!(decode_policy_text(REG_MULTI_SZ, &bytes).unwrap(), s);
        let sz = reg_string_bytes(s);
        assert_eq!(decode_policy_text(REG_SZ, &sz).unwrap(), s);
    }

    #[test]
    fn env_snapshot_expands_percent_references() {
        let mut s = EnvSnapshot::from_pairs(vec![
            ("SystemRoot".to_string(), r"C:\Windows".to_string()),
            ("USERPROFILE".to_string(), r"C:\Users\Demo".to_string()),
            ("SCOOP".to_string(), r"%USERPROFILE%\scoop".to_string()),
            ("ChocolateyInstall".to_string(), r"%ProgramData%\chocolatey".to_string()),
            ("ProgramData".to_string(), r"%SystemDrive%\ProgramData".to_string()),
            ("SystemDrive".to_string(), "C:".to_string()),
        ]);
        assert_eq!(s.get("SCOOP"), Some(r"C:\Users\Demo\scoop"));
        assert_eq!(s.get("ChocolateyInstall"), Some(r"C:\ProgramData\chocolatey"));
        assert_eq!(s.get("scoop"), Some(r"C:\Users\Demo\scoop")); // 大小写不敏感
        s.set("SCOOP_GLOBAL", r"C:\ProgramData\scoop");
        assert_eq!(s.get_path("SCOOP_GLOBAL"), Some(PathBuf::from(r"C:\ProgramData\scoop")));
        assert_eq!(
            expand_with_map(r"%NO_SUCH_VAR%\x", &BTreeMap::new()),
            r"%NO_SUCH_VAR%\x"
        );
    }

    #[test]
    fn discovers_scoop_and_chocolatey_browsers_from_env() {
        let root = tmp_dir("scoop");
        let scoop = root.join("scoop");
        let ld = root.join("localappdata");
        let ad = root.join("appdata");
        let choco = root.join("chocolatey");
        touch(&scoop.join(r"apps\firefox\current\firefox.exe"));
        touch(&scoop.join(r"apps\googlechrome\current\chrome.exe"));
        touch(&choco.join(r"bin\firefox.exe"));
        touch(&choco.join(r"lib\firefox\tools\firefox\firefox.exe"));

        let mut env = EnvSnapshot::empty();
        env.set("SCOOP", scoop.to_string_lossy());
        env.set("SCOOP_GLOBAL", root.join("scoop-global").to_string_lossy());
        env.set("CHOCOLATEYINSTALL", choco.to_string_lossy());
        env.set("LOCALAPPDATA", ld.to_string_lossy());
        env.set("APPDATA", ad.to_string_lossy());
        env.set("PROGRAMFILES", root.join("programfiles").to_string_lossy());
        let paths = UserPaths { local_appdata: ld.clone(), appdata: ad.clone() };

        let insts = discover_instances(&env, &paths, &[]);
        let ff: Vec<_> = insts.iter().filter(|i| i.kind == BrowserKind::Firefox).collect();
        assert_eq!(ff.len(), 1, "same profile root should be merged: {:?}", insts);
        assert_eq!(ff[0].source, "scoop");
        assert_eq!(ff[0].profile.to_ascii_lowercase(), ad.join(r"Mozilla\Firefox").to_string_lossy().to_ascii_lowercase());
        assert!(ff[0].label.contains("Scoop（用户）"));
        let ch: Vec<_> = insts.iter().filter(|i| i.kind == BrowserKind::Chrome).collect();
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0].source, "scoop");
        assert_eq!(
            ch[0].exe.to_ascii_lowercase(),
            scoop.join(r"apps\googlechrome\current\chrome.exe").to_string_lossy().to_ascii_lowercase()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn different_path_and_profile_is_a_different_browser() {
        let root = tmp_dir("split");
        let scoop = root.join("scoop");
        let pf = root.join("programfiles");
        let ld = root.join("localappdata");
        let ad = root.join("appdata");
        touch(&pf.join(r"Mozilla Firefox\firefox.exe"));
        touch(&scoop.join(r"apps\firefox\current\firefox.exe"));
        let persist_profile = scoop.join(r"persist\firefox\profile");
        std::fs::create_dir_all(&persist_profile).unwrap();
        std::fs::write(persist_profile.join("prefs.js"), b"").unwrap();

        let mut env = EnvSnapshot::empty();
        env.set("SCOOP", scoop.to_string_lossy());
        env.set("PROGRAMFILES", pf.to_string_lossy());
        env.set("LOCALAPPDATA", ld.to_string_lossy());
        env.set("APPDATA", ad.to_string_lossy());
        let paths = UserPaths { local_appdata: ld.clone(), appdata: ad.clone() };

        let insts = discover_instances(&env, &paths, &[]);
        let ff: Vec<_> = insts.iter().filter(|i| i.kind == BrowserKind::Firefox).collect();
        assert_eq!(ff.len(), 2, "{:?}", insts);
        let std_prof = ad.join(r"Mozilla\Firefox").to_string_lossy().to_ascii_lowercase();
        let persist_canon = std::fs::canonicalize(&persist_profile)
            .unwrap()
            .to_string_lossy()
            .replace("\\\\?\\", "")
            .to_ascii_lowercase();
        let profs: Vec<String> = ff.iter().map(|i| i.profile.to_ascii_lowercase()).collect();
        assert!(profs.contains(&std_prof), "{:?}", profs);
        assert!(profs.contains(&persist_canon), "{:?}", profs);
        assert_ne!(ff[0].key, ff[1].key);
        assert!(ff.iter().all(|i| i.name == "Firefox"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inspect_respects_prefs_and_detects_installed_extension() {
        let root = tmp_dir("inspect");
        let pf = root.join("programfiles");
        let ld = root.join("localappdata");
        let ad = root.join("appdata");
        touch(&pf.join(r"Mozilla Firefox\firefox.exe"));
        let prof = ad.join(r"Mozilla\Firefox\Profiles\abc.default");
        std::fs::create_dir_all(&prof).unwrap();
        std::fs::write(
            prof.join("extensions.json"),
            r#"{"addons":[{"id":"mirror-fastlane@morangsu.github.io","version":"1.0.0"}]}"#,
        )
        .unwrap();

        let mut env = EnvSnapshot::empty();
        env.set("PROGRAMFILES", pf.to_string_lossy());
        env.set("LOCALAPPDATA", ld.to_string_lossy());
        env.set("APPDATA", ad.to_string_lossy());
        let paths = UserPaths { local_appdata: ld.clone(), appdata: ad.clone() };
        let mut cfg = Config::default();

        // 默认勾选：已安装旧版 → needs-install
        let rep = inspect_with(&cfg, &env, &paths, &[]);
        let ff = rep.instances.iter().find(|i| i.kind == "firefox").unwrap();
        assert!(ff.enabled);
        assert_eq!(ff.extension_version.as_deref(), Some("1.0.0"));
        assert_eq!(ff.action, "needs-install");
        assert!(!ff.needs_manual_remove);

        // 取消勾选：提醒手动移除
        cfg.browser_prefs.set_enabled(&ff.key, false);
        let rep = inspect_with(&cfg, &env, &paths, &[]);
        let ff = rep.instances.iter().find(|i| i.kind == "firefox").unwrap();
        assert!(!ff.enabled);
        assert_eq!(ff.action, "disabled-installed");
        assert!(ff.needs_manual_remove);
        assert!(ff.message.contains("手动移除"));

        // 关闭提醒后不再提示
        cfg.browser_prefs.dismiss(&ff.key);
        let rep = inspect_with(&cfg, &env, &paths, &[]);
        let ff = rep.instances.iter().find(|i| i.kind == "firefox").unwrap();
        assert!(!ff.needs_manual_remove);
        assert!(!ff.message.contains("手动移除"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
