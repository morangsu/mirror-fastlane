//! Gopeed 进程生命周期：定位 exe、隐藏启动、存活判断、空闲判定与结束进程。
//!
//! Gopeed 2.0 支持 `--hidden`（启动后只驻留托盘、不显示主窗口），且桌面端的
//! 关闭行为是隐藏到托盘、没有退出 API，所以自动退出只能对"本服务拉起的进程"
//! 在确认全部任务结束后调用 TerminateProcess。

use serde_json::Value;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_READ,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, STARTF_USESHOWWINDOW, STARTUPINFOW,
};

use crate::platform::wide;

/// GET /api/v1/tasks 的空闲判定结果。Unknown 表示响应异常，不能据此结束进程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleState {
    Idle,
    Busy,
    Unknown,
}

/// 只有 done / error 视为终态；ready / waiting / running / pause 及其他未知状态都算忙碌，
/// 宁可让 Gopeed 多留一会儿，也不在还有任务时结束它。
pub fn classify_tasks_response(v: &Value) -> IdleState {
    if v.get("code").and_then(|c| c.as_i64()) != Some(0) {
        return IdleState::Unknown;
    }
    let Some(data) = v.get("data") else { return IdleState::Idle };
    if data.is_null() { return IdleState::Idle; }
    let Some(arr) = data.as_array() else { return IdleState::Unknown };
    for t in arr {
        let st = t.get("status").and_then(|s| s.as_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(st.as_str(), "done" | "error") {
            return IdleState::Busy;
        }
    }
    IdleState::Idle
}

/// 从 `"C:\path\gopeed.exe" "%1"` 这类协议注册命令里解析出 exe 路径。
pub fn parse_command_exe(cmd: &str) -> Option<String> {
    let s = cmd.trim();
    if s.is_empty() { return None; }
    if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"')?;
        let p = rest[..end].trim();
        return if p.is_empty() { None } else { Some(p.to_string()) };
    }
    let first = s.split_whitespace().next()?.trim();
    if first.is_empty() { None } else { Some(first.to_string()) }
}

fn reg_default_string(root: HKEY, sub: &str, value: &str) -> Option<String> {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let ok = RegOpenKeyExW(root, wide(sub).as_ptr(), 0, KEY_READ, &mut key);
        if ok != 0 { return None; }
        let mut buf = vec![0u16; 4096];
        let mut len = (buf.len() * 2) as u32;
        let ret = RegQueryValueExW(
            key,
            wide(value).as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut len,
        );
        RegCloseKey(key);
        if ret != 0 { return None; }
        let n = (len as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..n]);
        let s = s.trim_end_matches('\0').trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }
}

fn registry_gopeed_exe() -> Option<PathBuf> {
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Some(cmd) = reg_default_string(root, r"Software\Classes\gopeed\shell\open\command", "") {
            if let Some(p) = parse_command_exe(&cmd) {
                let pb = PathBuf::from(p);
                if pb.is_file() { return Some(pb); }
            }
        }
    }
    None
}

/// 优先使用配置里的 gopeed_path，其次从 gopeed: 协议注册表读取，再看常见安装目录。
pub fn resolve_gopeed_exe(configured: &str) -> Option<PathBuf> {
    let c = configured.trim().trim_matches('"').trim();
    if !c.is_empty() {
        let p = PathBuf::from(c);
        if p.is_file() { return Some(p); }
        // 配置的路径可能因 Gopeed 升级换目录而失效，继续回退到注册表/常见目录
    }
    if let Some(p) = registry_gopeed_exe() { return Some(p); }
    for var in ["LOCALAPPDATA", "ProgramFiles"] {
        if let Some(base) = std::env::var_os(var).map(PathBuf::from) {
            for rel in [r"Programs\Gopeed\gopeed.exe", r"Gopeed\gopeed.exe"] {
                let p = base.join(rel);
                if p.is_file() { return Some(p); }
            }
        }
    }
    // scoop 安装：%SCOOP%\apps\gopeed\current，及 scoop 默认的 ~/scoop、%ProgramData%\scoop
    let mut scoop_bases: Vec<PathBuf> = Vec::new();
    if let Some(s) = std::env::var_os("SCOOP") {
        scoop_bases.push(PathBuf::from(s));
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        scoop_bases.push(PathBuf::from(home).join("scoop"));
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        scoop_bases.push(PathBuf::from(pd).join("scoop"));
    }
    for base in scoop_bases {
        let p = base.join(r"apps\gopeed\current\gopeed.exe");
        if p.is_file() { return Some(p); }
    }
    None
}

/// 启动新进程并返回 PID。命令行为 `"<exe>" <args>`，不继承控制台窗口。
pub fn launch_process(exe: &Path, args: Option<&str>) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    if !exe.is_file() { return None; }
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let cmd = match args {
        Some(a) if !a.trim().is_empty() => format!("\"{}\" {}", exe.display(), a),
        _ => format!("\"{}\"", exe.display()),
    };
    let mut cmd_w: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
    let cwd_w: Option<Vec<u16>> = exe.parent().map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect());
    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        si.dwFlags = STARTF_USESHOWWINDOW;
        si.wShowWindow = 0; // SW_HIDE
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            cwd_w.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null()),
            &si,
            &mut pi,
        );
        if ok == 0 { return None; }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        Some(pi.dwProcessId)
    }
}

/// 以 `--hidden` 启动 Gopeed：只驻留托盘，不弹主窗口。
pub fn launch_hidden(exe: &Path) -> Option<u32> {
    launch_process(exe, Some("--hidden"))
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 { return false; }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() { return false; }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok != 0 && code == STILL_ACTIVE as u32
    }
}

/// 进程存活且映像名是 gopeed.exe，防止 PID 复用后误伤其他程序。
pub fn is_gopeed_process(pid: u32) -> bool {
    if pid == 0 { return false; }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() { return false; }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 { return false; }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit('\\')
            .next()
            .map(|n| n.eq_ignore_ascii_case("gopeed.exe"))
            .unwrap_or(false)
    }
}

/// 系统中是否已有 gopeed.exe 进程（用户手动打开或之前启动的）。
pub fn any_gopeed_process() -> bool {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 { return false; }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if name.eq_ignore_ascii_case("gopeed.exe") { found = true; break; }
                if Process32NextW(snap, &mut entry) == 0 { break; }
            }
        }
        CloseHandle(snap);
        found
    }
}

/// 结束进程并最多等 3 秒确认退出；返回是否已不再存活。
pub fn terminate_process(pid: u32) -> bool {
    if pid == 0 { return true; }
    const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE_ACCESS, 0, pid);
        if h.is_null() { return !is_process_alive(pid); }
        let ok = TerminateProcess(h, 0);
        if ok != 0 { WaitForSingleObject(h, 3000); }
        let dead = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
        CloseHandle(h);
        dead || !is_process_alive(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_exe_parsing() {
        assert_eq!(parse_command_exe(r#""D:\scoop\apps\gopeed\2.0.0\gopeed.exe" "%1""#),
            Some(r"D:\scoop\apps\gopeed\2.0.0\gopeed.exe".into()));
        assert_eq!(parse_command_exe(r"C:\Gopeed\gopeed.exe --hidden"), Some(r"C:\Gopeed\gopeed.exe".into()));
        assert_eq!(parse_command_exe("  "), None);
        assert_eq!(parse_command_exe(r#""""#), None);
    }

    #[test]
    fn tasks_idle_classification() {
        use serde_json::json;
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":[]})), IdleState::Idle);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":null})), IdleState::Idle);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":[{"status":"done"},{"status":"error"}]})), IdleState::Idle);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":[{"status":"done"},{"status":"running"}]})), IdleState::Busy);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":[{"status":"pause"}]})), IdleState::Busy);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":[{"status":"waiting"}]})), IdleState::Busy);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":[{"status":"ready"}]})), IdleState::Busy);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":[{}]})), IdleState::Busy);
        assert_eq!(classify_tasks_response(&json!({"code":1,"msg":"token"})), IdleState::Unknown);
        assert_eq!(classify_tasks_response(&json!({"code":0,"data":"bad"})), IdleState::Unknown);
    }

    #[test]
    fn configured_exe_is_used() {
        let dir = std::env::temp_dir().join("mfl_gopeed_exe_test");
        let _ = std::fs::create_dir_all(&dir);
        let exe = dir.join("gopeed.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        let got = resolve_gopeed_exe(&exe.to_string_lossy());
        assert_eq!(got.as_deref(), Some(exe.as_path()));
        let _ = std::fs::remove_file(&exe);
    }

    #[test]
    fn process_launch_and_terminate() {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let exe = PathBuf::from(root).join(r"System32\PING.EXE");
        if !exe.is_file() { return; }
        let pid = launch_process(&exe, Some("-n 30 127.0.0.1")).expect("spawn helper process");
        assert!(is_process_alive(pid));
        assert!(terminate_process(pid));
        assert!(!is_process_alive(pid));
    }
}
