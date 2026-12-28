//! 首次运行自举：把原 `install-mirror-fastlane.ps1` 的配置、部署与登录自启注册
//! 整合进 exe，用户只需双击 exe：
//!
//! 1. 普通权限阶段准备 `config.json`（随机 `client_secret`、探测 `gopeed_path`、
//!    明文令牌转 DPAPI 密文 —— DPAPI 必须由普通权限进程做，避免 UAC 输入了
//!    另一个管理员账号时密文绑定到错误用户）；
//! 2. 用 `ShellExecuteExW("runas")` 申请一次管理员权限，只做部署与计划任务
//!    注册/更新（`Register-ScheduledTask` 在非提权会话会被拒绝访问）；
//! 3. 管理员阶段注册“登录时触发、最低权限（Limited）运行”的计划任务并启动它，
//!    然后退出。服务由计划任务以普通（中等完整性）权限运行；
//! 4. 之后登录自启、服务本身始终以普通权限运行；再次双击已配置的 exe 不再提权，
//!    而是确保服务在跑、弹可关闭的启动提示，并打开 exe 配置窗口（与扩展设置页
//!    读写同一份 `config.json`）。

use serde::{Deserialize, Serialize};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, HANDLE, HWND, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Com::{
    CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, OpenProcessToken,
    WaitForSingleObject, CREATE_NO_WINDOW, INFINITE, PROCESS_INFORMATION, STARTF_USESHOWWINDOW,
    STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    SW_SHOWNORMAL,
};

use crate::browser_ext::{self, EnvSnapshot, ExtensionsReport, UserPaths};
use crate::config::Config;
use crate::gopeed::{resolve_gopeed_exe, terminate_process};
use crate::gopeed_setup::{self, SyncReport};
use crate::platform::wide;
use crate::{log, now_ms};

pub const TASK_NAME: &str = "Mirror Fastlane";
/// 自举/安装流程版本；改动计划任务参数、浏览器扩展策略或 Gopeed 自动配置时加 1，
/// 让旧安装双击 exe 时重新提权更新
pub const SETUP_VERSION: u32 = 3;
const SETUP_FILE: &str = "setup.json";
const EXTENSIONS_STATUS_FILE: &str = "extensions-status.json";
const EXE_NAME: &str = "mirror-fastlane.exe";
const LEGACY_TASK: &str = "MirrorFastlane Webhook Listener";
/// ShellExecuteEx 在用户取消 UAC 时返回的 Win32 错误码 ERROR_CANCELLED
pub const ERROR_CANCELLED_CODE: i32 = 1223;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SetupMarker {
    setup_version: u32,
    task_name: String,
    exe: String,
    installed_at: i64,
}

// ---------------------------------------------------------------------------
// 路径与状态判定
// ---------------------------------------------------------------------------

/// 目录是否可写（便携模式/自举写入前检查，避免在只读介质上把下载目录当数据目录）
fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".mfl-write-test-{}-{}", std::process::id(), now_ms()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 数据目录：exe 旁边已有 config.json / setup.json（已安装或便携模式）且目录可写就用
/// exe 所在目录；否则用 `%LOCALAPPDATA%\MirrorFastlane`。这样无论用户把 Release 的
/// exe 下载到下载目录、临时目录、U 盘还是只读介质，首次双击都能部署到固定位置。
pub fn default_data_dir(exe: &Path) -> PathBuf {
    let exe_dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    if (exe_dir.join("config.json").is_file() || exe_dir.join(SETUP_FILE).is_file())
        && dir_writable(&exe_dir)
    {
        return exe_dir;
    }
    if let Some(base) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        return base.join("MirrorFastlane");
    }
    exe_dir
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x
            .to_string_lossy()
            .eq_ignore_ascii_case(&y.to_string_lossy()),
        _ => false,
    }
}

/// 计划任务定义在 `%SystemRoot%\System32\Tasks\<任务名>`，普通权限可读，
/// 比启动 schtasks / PowerShell 查询更轻，也不会闪任何窗口。
fn task_exists(task_name: &str) -> bool {
    if task_name.trim().is_empty() {
        return false;
    }
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("Tasks").join(task_name).is_file()
}

fn marker_valid(data_dir: &Path, task_name: &str) -> bool {
    let Ok(raw) = std::fs::read_to_string(data_dir.join(SETUP_FILE)) else {
        return false;
    };
    let Ok(m) = serde_json::from_str::<SetupMarker>(&raw) else {
        return false;
    };
    m.setup_version >= SETUP_VERSION && m.task_name == task_name
}

/// 配置是否已完成：config.json 有密钥、当前 exe 就是部署目录里的那份、
/// 自举标记版本匹配、登录自启计划任务确实存在。
pub fn is_setup_complete(data_dir: &Path, exe: &Path, task_name: &str) -> bool {
    let cfg = Config::load(&data_dir.join("config.json"));
    if !cfg.secret_configured() {
        return false;
    }
    if !same_file(exe, &data_dir.join(EXE_NAME)) {
        return false;
    }
    if !marker_valid(data_dir, task_name) {
        return false;
    }
    task_exists(task_name)
}

pub fn port_open(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

// ---------------------------------------------------------------------------
// 进程 / 权限工具
// ---------------------------------------------------------------------------

pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev: TOKEN_ELEVATION = std::mem::zeroed();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

fn entry_name(entry: &PROCESSENTRY32W) -> String {
    let end = entry
        .szExeFile
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(entry.szExeFile.len());
    String::from_utf16_lossy(&entry.szExeFile[..end])
}

/// 返回（父进程 PID，父进程映像名）。
fn parent_info() -> (u32, String) {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return (0, String::new());
        }
        let me = GetCurrentProcessId();
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut parent = 0u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID == me {
                    parent = entry.th32ParentProcessID;
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        let mut name = String::new();
        if parent != 0 {
            let mut e2: PROCESSENTRY32W = std::mem::zeroed();
            e2.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut e2) != 0 {
                loop {
                    if e2.th32ProcessID == parent {
                        name = entry_name(&e2);
                        break;
                    }
                    if Process32NextW(snap, &mut e2) == 0 {
                        break;
                    }
                }
            }
        }
        CloseHandle(snap);
        (parent, name)
    }
}

/// 是否由任务计划程序（登录自启）拉起：父进程是 svchost.exe / taskhostw.exe 等。
/// 这种场景绝不能弹 UAC，按已有配置直接以当前（普通/受限）权限运行。
pub fn launched_by_task_scheduler() -> bool {
    let (_, name) = parent_info();
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), "svchost.exe" | "taskhostw.exe" | "services.exe")
}

/// 是否由资源管理器（双击）拉起：已配置时双击会打开 exe 配置窗口（而非静默退出）。
pub fn parent_is_explorer() -> bool {
    let (_, name) = parent_info();
    name.eq_ignore_ascii_case("explorer.exe")
}

pub fn current_user() -> String {
    match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) if !d.is_empty() && !u.is_empty() => format!("{}\\{}", d, u),
        (_, Ok(u)) if !u.is_empty() => u,
        _ => String::new(),
    }
}

fn stop_processes_by_name(names: &[&str], skip_pids: &[u32], log_file: &Path) {
    let pids: Vec<(u32, String)> = unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = Vec::new();
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let name = entry_name(&entry);
                let pid = entry.th32ProcessID;
                if !pids_skip(pid, skip_pids) && names.iter().any(|n| name.eq_ignore_ascii_case(n)) {
                    found.push((pid, name));
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    };
    for (pid, name) in pids {
        let ok = terminate_process(pid);
        log(
            log_file,
            &format!("SETUP stop {} pid={} terminated={}", name, pid, ok),
        );
    }
}

fn pids_skip(pid: u32, skip: &[u32]) -> bool {
    pid == 0 || skip.iter().any(|&s| s != 0 && s == pid)
}

// ---------------------------------------------------------------------------
// 配置准备
// ---------------------------------------------------------------------------

/// 生成 32 字节随机数的 64 位十六进制 client_secret。
pub fn new_secret() -> String {
    let mut buf = [0u8; 32];
    let ok = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if ok != 0 {
        // 极端情况下 BCrypt 不可用：用时间/进程熵经 SHA-256 兜底，至少保证不可预测性够用
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(now_ms().to_le_bytes());
        h.update(std::process::id().to_le_bytes());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        h.update(nanos.to_le_bytes());
        buf.copy_from_slice(&h.finalize());
    }
    let mut s = String::with_capacity(64);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// 补齐并规范化配置：随机密钥、默认端口/地址、gopeed 路径探测、明文令牌转 DPAPI。
pub fn prepare_config(config_file: &Path, log_file: &Path) -> Config {
    let existed = config_file.is_file();
    let mut cfg = Config::load(config_file);
    if !existed {
        log(log_file, "SETUP config.json 不存在，生成默认配置");
    }
    if cfg.gopeed_api_url.trim().is_empty() {
        cfg.gopeed_api_url = "http://127.0.0.1:9999".into();
    }
    if cfg.port == 0 {
        cfg.port = 19317;
    }
    cfg.direct_mode = true;
    if !cfg.secret_configured() {
        cfg.client_secret = new_secret();
        log(log_file, "SETUP 已生成随机 client_secret");
    }
    if cfg.gopeed_path.trim().is_empty() {
        if let Some(p) = resolve_gopeed_exe("") {
            cfg.gopeed_path = p.to_string_lossy().to_string();
            log(log_file, &format!("SETUP 探测到 gopeed_path={}", cfg.gopeed_path));
        }
    }
    if cfg.api_token.trim().is_empty() {
        cfg.api_token = new_secret();
        log(log_file, "SETUP 已生成随机 Gopeed API 令牌（将由本程序自动写入 Gopeed）");
    }
    let token = cfg.api_token.trim().to_string();
    if token.len() >= 8 && !token.starts_with("dpapi:") {
        if let Some(enc) = crate::platform::dpapi_protect(&token) {
            cfg.api_token = format!("dpapi:{}", enc);
            log(log_file, "SETUP api_token 已转为 DPAPI 密文");
        }
    }
    cfg
}

// ---------------------------------------------------------------------------
// 部署与计划任务注册（管理员阶段）
// ---------------------------------------------------------------------------

pub(crate) fn system32() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
}

fn deploy_files(data_dir: &Path, source_exe: &Path, log_file: &Path) -> Result<(), String> {
    let dest = data_dir.join(EXE_NAME);
    if !same_file(source_exe, &dest) {
        let mut last = String::new();
        for _ in 0..8 {
            match std::fs::copy(source_exe, &dest) {
                Ok(_) => {
                    last.clear();
                    break;
                }
                Err(e) => {
                    last = e.to_string();
                    std::thread::sleep(Duration::from_millis(160));
                }
            }
        }
        if !last.is_empty() {
            return Err(format!("复制 {} -> {} 失败：{}", source_exe.display(), dest.display(), last));
        }
        log(log_file, &format!("SETUP 已部署 exe 到 {}", dest.display()));
    }
    let mirrors_dest = data_dir.join("builtin-mirrors.json");
    let src_dir = source_exe.parent().unwrap_or_else(|| Path::new("."));
    let candidates = [
        src_dir.join("builtin-mirrors.json"),
        src_dir.join("data").join("builtin-mirrors.json"),
    ];
    if let Some(src) = candidates.iter().find(|p| p.is_file()) {
        if !same_file(src, &mirrors_dest) {
            match std::fs::copy(src, &mirrors_dest) {
                Ok(_) => log(log_file, &format!("SETUP 已部署 builtin-mirrors.json（来自 {}）", src.display())),
                Err(e) => log(log_file, &format!("SETUP 复制 builtin-mirrors.json 失败：{}", e)),
            }
        }
    } else if !mirrors_dest.is_file() {
        match std::fs::write(&mirrors_dest, crate::embedded_mirrors()) {
            Ok(_) => log(log_file, "SETUP 已写出内置镜像清单"),
            Err(e) => log(log_file, &format!("SETUP 写 builtin-mirrors.json 失败：{}", e)),
        }
    }
    Ok(())
}

/// 传一个参数给子进程时的 Windows 命令行转义（CommandLineToArgvW 规则）。
fn quote_arg(s: &str) -> String {
    if !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == '"') {
        return s.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in s.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                if backslashes > 0 {
                    out.push_str(&"\\".repeat(backslashes));
                    backslashes = 0;
                }
                out.push(ch);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// 启动子进程并等待退出。`hide` 为 true 时隐藏控制台/主窗口（注册任务、命令行脚本）；
/// 为 false 时只隐藏控制台（CREATE_NO_WINDOW），让 PowerShell 弹出的 WinForms 窗口正常显示。
fn run_wait(exe: &Path, args: &str, hide: bool) -> Option<u32> {
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let cmd = format!("\"{}\" {}", exe.display(), args);
    let mut cmd_w: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        if hide {
            si.dwFlags = STARTF_USESHOWWINDOW;
            si.wShowWindow = 0; // SW_HIDE
        }
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        );
        if ok == 0 {
            return None;
        }
        CloseHandle(pi.hThread);
        let wait = WaitForSingleObject(pi.hProcess, INFINITE);
        let mut code = 0u32;
        let got = GetExitCodeProcess(pi.hProcess, &mut code);
        CloseHandle(pi.hProcess);
        if wait == WAIT_OBJECT_0 && got != 0 {
            Some(code)
        } else {
            None
        }
    }
}

fn run_hidden_wait(exe: &Path, args: &str) -> Option<u32> {
    run_wait(exe, args, true)
}

pub(crate) fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 计划任务注册脚本：登录触发、最低权限（Limited）运行、失败重启 3 次、
/// 允许电池供电、不限制运行时长、忽略重复实例。以 UTF-16LE + Base64 传给
/// `powershell.exe -EncodedCommand`，彻底避开路径空格/引号转义问题。
fn build_register_script(exe: &Path, task_name: &str, user: &str, legacy_task: &str) -> String {
    let exe_q = ps_quote(&exe.to_string_lossy());
    let task_q = ps_quote(task_name);
    let legacy_q = ps_quote(legacy_task);
    let user_q = ps_quote(user);
    format!(
        r#"$ErrorActionPreference = 'Stop'
$taskName = {task}
$exe = {exe}
$legacy = {legacy}
$userId = {user}
$action = New-ScheduledTaskAction -Execute $exe -Argument '--service'
$trigger = New-ScheduledTaskTrigger -AtLogOn
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -MultipleInstances IgnoreNew -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit ([TimeSpan]::Zero)
$registered = $false
if ($userId) {{
  try {{
    $principal = New-ScheduledTaskPrincipal -UserId $userId -LogonType Interactive -RunLevel Limited
    Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force -ErrorAction Stop | Out-Null
    $registered = $true
  }} catch {{ }}
}}
if (-not $registered) {{
  try {{
    $current = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
    $principal = New-ScheduledTaskPrincipal -UserId $current -LogonType Interactive -RunLevel Limited
    Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force -ErrorAction Stop | Out-Null
    $registered = $true
  }} catch {{ exit 10 }}
}}
try {{
  Unregister-ScheduledTask -TaskName $legacy -Confirm:$false -ErrorAction SilentlyContinue
  Start-ScheduledTask -TaskName $taskName -ErrorAction Stop
}} catch {{ exit 11 }}
exit 0
"#,
        task = task_q,
        exe = exe_q,
        legacy = legacy_q,
        user = user_q,
    )
}

pub(crate) fn encode_powershell(script: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn run_powershell(script: &str) -> Option<u32> {
    let exe = system32().join(r"WindowsPowerShell\v1.0\powershell.exe");
    if !exe.is_file() {
        return None;
    }
    let args = format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
        encode_powershell(script)
    );
    run_hidden_wait(&exe, &args)
}

/// 运行 PowerShell 并等待其 GUI 窗口关闭：只隐藏控制台，不隐藏 WinForms 窗体。
/// 配置窗口脚本约 13 KB，UTF-16 Base64 后会超过 Windows 命令行 32767 字符上限，
/// 所以写成带 BOM 的临时 .ps1 再 `-File` 运行（PowerShell 5.1 靠 BOM 正确识别 UTF-8 中文）。
pub(crate) fn run_powershell_ui(script: &str) -> Option<u32> {
    let exe = system32().join(r"WindowsPowerShell\v1.0\powershell.exe");
    if !exe.is_file() {
        return None;
    }
    let tmp = std::env::temp_dir().join(format!(
        "mirror-fastlane-gui-{}-{}.ps1",
        std::process::id(),
        now_ms()
    ));
    let mut bytes = Vec::with_capacity(script.len() + 3);
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(script.as_bytes());
    std::fs::write(&tmp, &bytes).ok()?;
    let args = format!(
        "-NoProfile -STA -ExecutionPolicy Bypass -File {}",
        quote_arg(&tmp.to_string_lossy())
    );
    let code = run_wait(&exe, &args, false);
    let _ = std::fs::remove_file(&tmp);
    code
}

fn write_marker(data_dir: &Path, task_name: &str, exe: &Path) -> std::io::Result<()> {
    let marker = SetupMarker {
        setup_version: SETUP_VERSION,
        task_name: task_name.to_string(),
        exe: exe.to_string_lossy().to_string(),
        installed_at: now_ms(),
    };
    let text = serde_json::to_string_pretty(&marker).unwrap_or_default();
    std::fs::write(data_dir.join(SETUP_FILE), format!("{}\n", text))
}

pub fn write_extensions_status(data_dir: &Path, report: &ExtensionsReport, log_file: &Path) {
    let path = data_dir.join(EXTENSIONS_STATUS_FILE);
    match serde_json::to_string_pretty(report) {
        Ok(text) => {
            if let Err(e) = std::fs::write(&path, format!("{}\n", text)) {
                log(log_file, &format!("SETUP 写 {} 失败：{}", path.display(), e));
            }
        }
        Err(e) => log(log_file, &format!("SETUP 序列化扩展状态失败：{}", e)),
    }
}

fn setup_elevated(
    data_dir: &Path,
    source_exe: &Path,
    task_name: &str,
    user: &str,
    parent_pid: u32,
    log_file: &Path,
    cfg: &Config,
    user_paths: &UserPaths,
    env: &EnvSnapshot,
) -> i32 {
    let me = unsafe { GetCurrentProcessId() };
    let (actual_parent, _) = parent_info();
    let skip = [me, parent_pid, actual_parent];
    stop_processes_by_name(&[EXE_NAME, "mfl-hook-rs.exe"], &skip, log_file);

    if let Err(e) = deploy_files(data_dir, source_exe, log_file) {
        log(log_file, &format!("SETUP deploy failed: {}", e));
        return 3;
    }

    // 浏览器扩展：按配置里每个浏览器实例的勾选（默认全选）写入/移除安装策略（需要管理员）
    let ext_report = browser_ext::apply_all(cfg, env, user_paths, log_file);
    write_extensions_status(data_dir, &ext_report, log_file);

    let target_exe = data_dir.join(EXE_NAME);
    let script = build_register_script(&target_exe, task_name, user, LEGACY_TASK);
    match run_powershell(&script) {
        Some(0) => {}
        Some(code) => {
            log(log_file, &format!("SETUP powershell task register failed exit={}", code));
            return 2;
        }
        None => {
            log(log_file, "SETUP powershell unavailable or failed to launch");
            return 4;
        }
    }

    let port = if cfg.port == 0 { 19317 } else { cfg.port };
    let mut up = false;
    for _ in 0..40 {
        if port_open(port) {
            up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    log(
        log_file,
        &format!(
            "SETUP task '{}' registered & started (normal privileges); port {} {}",
            task_name,
            port,
            if up { "reachable" } else { "not reachable yet" }
        ),
    );
    if let Err(e) = write_marker(data_dir, task_name, &target_exe) {
        log(log_file, &format!("SETUP write setup.json failed: {}", e));
    }
    0
}

// ---------------------------------------------------------------------------
// 提权与结果提示
// ---------------------------------------------------------------------------

/// 以管理员身份重新启动自身执行 `--setup-elevated`，等待其结束并返回退出码。
fn elevate_setup(
    data_dir: &Path,
    source_exe: &Path,
    task_name: &str,
    user: &str,
    parent_pid: u32,
    user_paths: &UserPaths,
    env_file: Option<&Path>,
) -> Result<i32, String> {
    let mut params = format!(
        "--setup-elevated --data-dir {} --source-exe {} --task-name {} --user {} --parent-pid {}",
        quote_arg(&data_dir.to_string_lossy()),
        quote_arg(&source_exe.to_string_lossy()),
        quote_arg(task_name),
        quote_arg(user),
        parent_pid,
    );
    // 管理员进程可能运行在另一个管理员账户下，显式把原用户的浏览器 profile 路径带过去，
    // 否则会去扫描管理员账户的 Edge/Firefox 数据而漏装扩展
    if !user_paths.local_appdata.as_os_str().is_empty() {
        params.push_str(&format!(
            " --user-localappdata {}",
            quote_arg(&user_paths.local_appdata.to_string_lossy())
        ));
    }
    if !user_paths.appdata.as_os_str().is_empty() {
        params.push_str(&format!(
            " --user-appdata {}",
            quote_arg(&user_paths.appdata.to_string_lossy())
        ));
    }
    // 把普通权限阶段捕获的环境变量（用户变量 + 系统变量）带到管理员进程，
    // 避免 UAC 换成另一个管理员账户时读不到原用户的 SCOOP / ChocolateyInstall 等路径
    if let Some(ef) = env_file {
        params.push_str(&format!(" --env-file {}", quote_arg(&ef.to_string_lossy())));
    }
    let verb = wide("runas");
    let file = wide(&source_exe.to_string_lossy());
    let params_w = wide(&params);
    let dir_w = wide(&data_dir.to_string_lossy());
    unsafe {
        let _ = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params_w.as_ptr();
        info.lpDirectory = dir_w.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        let ok = ShellExecuteExW(&mut info);
        if ok == 0 {
            let err = GetLastError() as i32;
            if err == ERROR_CANCELLED_CODE {
                return Ok(ERROR_CANCELLED_CODE);
            }
            return Err(format!("ShellExecuteEx 失败（错误码 {}）", err));
        }
        let h = info.hProcess;
        if h.is_null() {
            return Err("提权进程句柄为空".into());
        }
        WaitForSingleObject(h, INFINITE);
        let mut code = 0u32;
        let got = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        if got == 0 {
            return Err("无法读取提权进程退出码".into());
        }
        Ok(code as i32)
    }
}

pub fn show_info(text: &str) {
    show_message(text, false);
}

fn show_message(text: &str, error: bool) {
    let title = wide("Mirror Fastlane");
    let body = wide(text);
    let flags = MB_OK
        | if error { MB_ICONERROR } else { MB_ICONINFORMATION }
        | MB_SETFOREGROUND
        | MB_TOPMOST;
    unsafe {
        MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), flags);
    }
}

fn copy_clipboard(text: &str) -> bool {
    const CF_UNICODETEXT: u32 = 13;
    let utf16: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = utf16.len() * 2;
    unsafe {
        for _ in 0..5 {
            if OpenClipboard(std::ptr::null_mut() as HWND) == 0 {
                std::thread::sleep(Duration::from_millis(60));
                continue;
            }
            EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
            let mut ok = false;
            if !h.is_null() {
                let p = GlobalLock(h) as *mut u8;
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(utf16.as_ptr() as *const u8, p, bytes);
                    GlobalUnlock(h);
                }
                if !SetClipboardData(CF_UNICODETEXT, h).is_null() {
                    ok = true;
                } else {
                    GlobalFree(h);
                }
            }
            CloseClipboard();
            if ok {
                return true;
            }
        }
    }
    false
}

fn err_text(code: i32) -> &'static str {
    match code {
        2 => "注册或启动登录自启任务失败",
        3 => "部署程序文件失败",
        4 => "系统缺少 PowerShell，无法注册登录自启任务",
        _ => "未知错误",
    }
}

fn notify_success(
    _data_dir: &Path,
    config_file: &Path,
    _log_file: &Path,
    gopeed: &SyncReport,
    extensions: Option<&ExtensionsReport>,
) -> i32 {
    let cfg = Config::load(config_file);
    let secret = cfg.client_secret.trim().to_string();
    let copied = copy_clipboard(&secret);
    let mut lines: Vec<String> = Vec::new();
    lines.push("Mirror Fastlane 配置完成。".into());
    lines.push(String::new());
    if port_open(cfg.port) {
        lines.push("本机服务已以普通权限启动，以后登录 Windows 会自动启动。".into());
    } else {
        lines.push("已注册登录自启；服务会以普通权限在下次登录时自动启动。".into());
    }
    lines.push(String::new());
    lines.push("【浏览器扩展】".into());
    let mut shown_ext = false;
    if let Some(ext) = extensions {
        for inst in &ext.instances {
            lines.push(format!("• {}：{}", inst.label, inst.message));
            shown_ext = true;
        }
    }
    if !shown_ext {
        lines.push("未检测到 Edge / Firefox / Chrome；安装浏览器后重新双击本程序即可自动配置扩展。".into());
    }
    lines.push(String::new());
    lines.push("【Gopeed】".into());
    match gopeed.status.as_str() {
        "configured" => lines.push(
            "已自动开启 TCP API、写入令牌与 Webhook（并关闭冲突的脚本/GitHub 镜像），下次启动 Gopeed 生效。".into(),
        ),
        "already" => lines.push("API 令牌与 Webhook 已是最新，无需修改。".into()),
        "deferred-running" => lines.push(
            "检测到 Gopeed 正在运行，已避免打断下载任务；退出 Gopeed 后本机服务会自动完成配置。".into(),
        ),
        "no-db" => lines.push(
            "尚未发现 Gopeed 配置数据库（Gopeed 可能尚未启动过）；启动并退出一次 Gopeed 后本机服务会自动完成配置。".into(),
        ),
        "not-found" => lines.push(
            "未找到 gopeed.exe；安装 Gopeed 并重启本机服务后会自动发现并配置。".into(),
        ),
        _ => lines.push(format!("自动配置失败：{}（可在扩展设置页手动填写）", gopeed.message)),
    }
    lines.push(String::new());
    lines.push("【本机服务密钥】".into());
    if copied {
        lines.push("已复制到剪贴板；扩展安装后会自动从本机服务获取，一般无需手动粘贴。".into());
    } else {
        lines.push(format!(
            "扩展会自动获取；如无法自动连接，可在设置窗口点「复制服务密钥」。当前密钥：{}",
            secret
        ));
    }
    lines.push(String::new());
    lines.push("下一步：重启 Edge / Firefox 让扩展自动安装或更新（若已安装，刷新即可）；".into());
    lines.push("打开扩展设置页点一下「一键开启」，之后点击 GitHub 下载即可自动走 Gopeed 并校验。".into());
    lines.push(String::new());
    lines.push(format!("配置文件：{}", config_file.display()));
    show_message(&lines.join("\r\n"), false);
    0
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 由普通权限进程调用（用户双击 exe 或直接运行）。返回进程退出码。
pub fn bootstrap(data_dir: &Path, config_file: &Path, exe: &Path, task_name: &str) -> i32 {
    if let Err(e) = std::fs::create_dir_all(data_dir) {
        show_message(&format!("无法创建部署目录：\n{}\n{}", data_dir.display(), e), true);
        return 1;
    }
    let log_file = data_dir.join("webhook-listener.log");
    let user_paths = UserPaths::current();
    log(
        &log_file,
        &format!(
            "SETUP begin exe={} data_dir={} elevated={} local={} roaming={}",
            exe.display(),
            data_dir.display(),
            is_elevated(),
            user_paths.local_appdata.display(),
            user_paths.appdata.display()
        ),
    );
    let env = EnvSnapshot::capture_local();
    let cfg = prepare_config(config_file, &log_file);
    if let Err(e) = cfg.save(config_file) {
        log(&log_file, &format!("SETUP save config failed: {}", e));
        show_message(&format!("写入配置失败：\n{}\n{}", config_file.display(), e), true);
        return 1;
    }
    log(
        &log_file,
        &format!(
            "SETUP config ready secret={} token={} gopeed_path={}",
            cfg.secret_configured(),
            cfg.token_configured(),
            if cfg.gopeed_path.trim().is_empty() { "<none>" } else { cfg.gopeed_path.as_str() }
        ),
    );
    // 自动配置 Gopeed：在普通用户权限下进行，令牌 DPAPI 解密与用户目录写入都可靠；
    // Gopeed 正在运行时不强杀，交给服务后台在它退出后补写。
    let gopeed_report = gopeed_setup::ensure_configured(&cfg, &log_file);
    log(
        &log_file,
        &format!(
            "SETUP gopeed sync status={} db={}",
            gopeed_report.status,
            gopeed_report.db_path.as_deref().unwrap_or("<none>")
        ),
    );

    // 先以普通权限尝试部署（旧实例可能锁着 exe，失败会在管理员阶段重试）。
    // 若复制成功，后续提权运行部署目录里的新副本，不再依赖下载目录/临时目录路径。
    let deployed = data_dir.join(EXE_NAME);
    let deployed_ok = deploy_files(data_dir, exe, &log_file).is_ok();
    let elevate_exe = if deployed_ok { deployed.clone() } else { exe.to_path_buf() };

    let code = if is_elevated() {
        setup_elevated(
            data_dir,
            &elevate_exe,
            task_name,
            &current_user(),
            0,
            &log_file,
            &cfg,
            &user_paths,
            &env,
        )
    } else {
        let (parent_pid, _) = parent_info();
        // 写一份环境快照供管理员进程使用（原用户的用户变量 + 系统变量）
        let env_file = std::env::temp_dir().join(format!(
            "mfl-user-env-{}-{}.json",
            std::process::id(),
            now_ms()
        ));
        let env_arg = if env.save_file(&env_file).is_ok() {
            Some(env_file.clone())
        } else {
            log(&log_file, "SETUP 写环境变量快照失败，管理员阶段将自行读取环境");
            None
        };
        let result = elevate_setup(
            data_dir,
            &elevate_exe,
            task_name,
            &current_user(),
            parent_pid,
            &user_paths,
            env_arg.as_deref(),
        );
        let _ = std::fs::remove_file(&env_file);
        match result {
            Ok(c) => c,
            Err(e) => {
                log(&log_file, &format!("SETUP elevation failed: {}", e));
                show_message(&format!("申请管理员权限失败：\n{}\n日志：{}", e, log_file.display()), true);
                return 1;
            }
        }
    };

    if code == ERROR_CANCELLED_CODE {
        log(&log_file, "SETUP canceled: user declined UAC");
        show_message("已取消管理员授权，配置未完成。\n再次运行本程序可重新配置。", true);
        return 1;
    }
    if code != 0 {
        log(&log_file, &format!("SETUP failed code={}", code));
        show_message(
            &format!(
                "配置失败：{}\n错误码：{}\n日志：{}",
                err_text(code),
                code,
                log_file.display()
            ),
            true,
        );
        return code;
    }
    let ext_report = std::fs::read_to_string(data_dir.join(EXTENSIONS_STATUS_FILE))
        .ok()
        .and_then(|s| serde_json::from_str::<ExtensionsReport>(&s).ok());
    let ext_summary = ext_report
        .as_ref()
        .map(|r| {
            r.instances
                .iter()
                .map(|i| format!("{}={}", i.kind, i.action))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_else(|| "unknown".to_string());
    log(&log_file, &format!("SETUP done task={} ext=[{}]", task_name, ext_summary));
    notify_success(data_dir, config_file, &log_file, &gopeed_report, ext_report.as_ref())
}

/// `--setup-elevated` 入口：管理员进程执行部署、扩展策略配置 + 注册计划任务并启动服务。
pub fn run_elevated(
    data_dir: &Path,
    source_exe: &Path,
    task_name: &str,
    user: &str,
    parent_pid: u32,
    user_local_appdata: Option<String>,
    user_appdata: Option<String>,
    env_file: Option<String>,
) -> i32 {
    if std::fs::create_dir_all(data_dir).is_err() {
        return 1;
    }
    let log_file = data_dir.join("webhook-listener.log");
    log(
        &log_file,
        &format!(
            "SETUP elevated start data_dir={} source_exe={} user={}",
            data_dir.display(),
            source_exe.display(),
            user
        ),
    );
    if !is_elevated() {
        log(&log_file, "SETUP elevated aborted: process is not elevated");
        return 1;
    }
    let config_file = data_dir.join("config.json");
    let cfg = prepare_config(&config_file, &log_file);
    if let Err(e) = cfg.save(&config_file) {
        log(&log_file, &format!("SETUP elevated save config failed: {}", e));
        return 1;
    }
    let effective_user = if user.trim().is_empty() { current_user() } else { user.to_string() };
    let user_paths = UserPaths::from_args(user_local_appdata, user_appdata);
    let env = EnvSnapshot::load_or_capture(env_file.as_deref().map(Path::new));
    log(
        &log_file,
        &format!(
            "SETUP env snapshot scoop={} scoop_global={} choco={}",
            env.get("SCOOP").unwrap_or("<unset>"),
            env.get("SCOOP_GLOBAL").unwrap_or("<unset>"),
            env.get("CHOCOLATEYINSTALL").unwrap_or("<unset>"),
        ),
    );
    let code = setup_elevated(
        data_dir,
        source_exe,
        task_name,
        &effective_user,
        parent_pid,
        &log_file,
        &cfg,
        &user_paths,
        &env,
    );
    log(&log_file, &format!("SETUP elevated end code={}", code));
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mfl_setup_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn secret_is_64_hex_and_random() {
        let a = new_secret();
        let b = new_secret();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a, a.to_ascii_lowercase());
        assert_ne!(a, b);
    }

    #[test]
    fn prepare_config_creates_and_preserves() {
        let dir = tmp_dir("config");
        let cfg_file = dir.join("config.json");
        let log_file = dir.join("test.log");
        let c1 = prepare_config(&cfg_file, &log_file);
        assert!(c1.secret_configured());
        assert!(c1.token_configured());
        assert!(c1.api_token.starts_with("dpapi:"));
        assert_eq!(c1.port, 19317);
        assert_eq!(c1.gopeed_api_url, "http://127.0.0.1:9999");
        assert!(c1.direct_mode);
        c1.save(&cfg_file).unwrap();

        let mut second: Config = Config::load(&cfg_file);
        second.client_secret = "keep-this-secret-0123456789".into();
        second.api_token = "plain-token-0123456789".into();
        second.gopeed_auto_exit = false;
        second.save(&cfg_file).unwrap();
        let c2 = prepare_config(&cfg_file, &log_file);
        assert_eq!(c2.client_secret, "keep-this-secret-0123456789");
        assert!(c2.api_token.starts_with("dpapi:"));
        assert_eq!(c2.resolved_api_token(), "plain-token-0123456789");
        assert!(!c2.gopeed_auto_exit);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_data_dir_uses_portable_only_when_config_exists_and_writable() {
        let dir = tmp_dir("datadir");
        let exe = dir.join("mirror-fastlane-service.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        // 无 config/setup：不用下载目录，回退 LocalAppData
        let got = default_data_dir(&exe);
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            assert_eq!(got, PathBuf::from(base).join("MirrorFastlane"));
        }
        // 有 config.json 且目录可写：便携模式使用 exe 目录
        std::fs::write(dir.join("config.json"), b"{}").unwrap();
        assert_eq!(default_data_dir(&exe), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_requires_version_and_task_name() {
        let dir = tmp_dir("marker");
        let exe = dir.join(EXE_NAME);
        std::fs::write(&exe, b"MZ").unwrap();
        assert!(!marker_valid(&dir, TASK_NAME));
        write_marker(&dir, TASK_NAME, &exe).unwrap();
        assert!(marker_valid(&dir, TASK_NAME));
        assert!(!marker_valid(&dir, "Other Task"));
        let m = SetupMarker {
            setup_version: SETUP_VERSION.saturating_sub(1),
            task_name: TASK_NAME.into(),
            exe: exe.to_string_lossy().into(),
            installed_at: 0,
        };
        std::fs::write(dir.join(SETUP_FILE), serde_json::to_string(&m).unwrap()).unwrap();
        assert!(!marker_valid(&dir, TASK_NAME));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quote_arg_handles_spaces_and_quotes() {
        assert_eq!(quote_arg("abc"), "abc");
        assert_eq!(quote_arg(r"C:\Program Files\a.exe"), r#""C:\Program Files\a.exe""#);
        assert_eq!(quote_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_arg(r#"a "b" c"#), r#""a \"b\" c""#);
    }

    #[test]
    fn register_script_escapes_quotes_and_encodes_as_utf16() {
        let exe = PathBuf::from(r"C:\O'Brien Dir\mirror-fastlane.exe");
        let script = build_register_script(&exe, TASK_NAME, r"PC\O'Brien", LEGACY_TASK);
        assert!(script.contains(r"'C:\O''Brien Dir\mirror-fastlane.exe'"));
        assert!(script.contains(r"'PC\O''Brien'"));
        assert!(script.contains("-RunLevel Limited"));
        assert!(script.contains("-RestartCount 3"));
        assert!(script.contains("-AllowStartIfOnBatteries"));
        assert!(script.contains("-ExecutionTimeLimit ([TimeSpan]::Zero)"));
        assert!(script.contains("-Argument '--service'"));
        let encoded = encode_powershell(&script);
        use base64::Engine;
        let raw = base64::engine::general_purpose::STANDARD.decode(&encoded).unwrap();
        let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), script);
    }

    #[test]
    fn register_script_has_no_powershell_syntax_errors() {
        let ps = system32().join(r"WindowsPowerShell\v1.0\powershell.exe");
        if !ps.is_file() {
            return;
        }
        let dir = tmp_dir("psparse");
        let exe = dir.join(EXE_NAME);
        let script = build_register_script(&exe, TASK_NAME, r"PC\User", LEGACY_TASK);
        let file = dir.join("register.ps1");
        std::fs::write(&file, &script).unwrap();
        let path_ps = ps_quote(&file.to_string_lossy());
        let check = format!(
            "$t=$null; $e=$null; [void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$t, [ref]$e); if ($e -and $e.Count -gt 0) {{ $e | ForEach-Object {{ [Console]::Error.WriteLine($_.Message) }}; exit 1 }}; exit 0",
            path_ps
        );
        let args = format!(
            "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
            encode_powershell(&check)
        );
        assert_eq!(run_hidden_wait(&ps, &args), Some(0), "generated PowerShell script has syntax errors");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
