// Windows 平台能力：DPAPI 凭据、WinHTTP 回源、WinRT Toast 通知
#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use windows_sys::Win32::Foundation::{LocalFree, HANDLE};
use windows_sys::Win32::System::Registry::HKEY;
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB};

pub fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn read_token_file(path: &std::path::Path) -> String {
    let Ok(raw) = std::fs::read_to_string(path) else { return String::new() };
    let line = raw
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .unwrap_or("");
    if line.is_empty() { return String::new(); }
    if let Some(encoded) = line.strip_prefix("dpapi:") {
        return dpapi_unprotect(encoded.trim()).unwrap_or_default();
    }
    line.to_string()
}

pub fn dpapi_protect(plain: &str) -> Option<String> {
    use base64::Engine;
    let bytes = plain.as_bytes();
    let blob_in = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut blob_out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
    let ok = unsafe {
        CryptProtectData(
            &blob_in,
            ptr::null(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            0,
            &mut blob_out,
        )
    };
    if ok == 0 || blob_out.pbData.is_null() { return None; }
    let cipher = unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize) };
    let b64 = base64::engine::general_purpose::STANDARD.encode(cipher);
    unsafe { LocalFree(blob_out.pbData as HANDLE); }
    Some(b64)
}

pub fn dpapi_unprotect(b64: &str) -> Option<String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let blob_in = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut blob_out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: ptr::null_mut() };
    let ok = unsafe {
        CryptUnprotectData(
            &blob_in,
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            0,
            &mut blob_out,
        )
    };
    if ok == 0 || blob_out.pbData.is_null() { return None; }
    let plain = unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize) };
    let s = String::from_utf8_lossy(plain).trim().to_string();
    unsafe { LocalFree(blob_out.pbData as HANDLE); }
    Some(s)
}

fn valid_token(s: &str) -> bool {
    let t = s.trim();
    t.len() >= 8 && t.len() <= 512 && !t.chars().any(|c| c.is_whitespace())
}

pub fn get_api_token(token_file: Option<&std::path::Path>, default_file: &std::path::Path) -> String {
    for p in [token_file, Some(default_file)].into_iter().flatten() {
        let v = read_token_file(p);
        if valid_token(&v) { return v.trim().to_string(); }
    }
    if let Ok(v) = std::env::var("GITHUB_TOKEN") {
        if valid_token(&v) { return v.trim().to_string(); }
    }
    // 用户级 / 系统级环境变量（无需重启进程）
    for (root, sub) in [
        (windows_sys::Win32::System::Registry::HKEY_CURRENT_USER, "Environment"),
        (windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"),
    ] {
        let mut key: HKEY = ptr::null_mut();
        let ok = unsafe {
            windows_sys::Win32::System::Registry::RegOpenKeyExW(
                root,
                wide(sub).as_ptr(),
                0,
                windows_sys::Win32::System::Registry::KEY_READ,
                &mut key,
            )
        };
        if ok != 0 { continue; }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ret = unsafe {
            windows_sys::Win32::System::Registry::RegQueryValueExW(
                key,
                wide("GITHUB_TOKEN").as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                buf.as_mut_ptr() as *mut u8,
                &mut len,
            )
        };
        unsafe { windows_sys::Win32::System::Registry::RegCloseKey(key); }
        if ret == 0 {
            let s = String::from_utf16_lossy(&buf[..(len as usize / 2)]);
            if valid_token(&s) { return s.trim().to_string(); }
        }
    }
    String::new()
}

pub struct HttpResponse {
    pub status: u32,
    pub body: Vec<u8>,
}

pub fn http_request(
    host: &str, port: u16, secure: bool, method: &str, path: &str,
    headers: &str, body: &[u8], timeout_ms: u32,
) -> Option<HttpResponse> {
    let session = unsafe {
        WinHttpOpen(
            wide("MirrorFastlane").as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        )
    };
    if session.is_null() { return None; }
    unsafe { WinHttpSetTimeouts(session, timeout_ms as i32, timeout_ms as i32, timeout_ms as i32, timeout_ms as i32); }
    let connect = unsafe { WinHttpConnect(session, wide(host).as_ptr(), port, 0) };
    if connect.is_null() {
        unsafe { WinHttpCloseHandle(session); }
        return None;
    }
    let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
    let req = unsafe {
        WinHttpOpenRequest(
            connect,
            wide(method).as_ptr(),
            wide(path).as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    };
    if req.is_null() {
        unsafe { WinHttpCloseHandle(connect); WinHttpCloseHandle(session); }
        return None;
    }
    let hdr = wide(headers);
    let sent = unsafe {
        WinHttpSendRequest(req, hdr.as_ptr(), hdr.len() as u32 - 1,
            body.as_ptr() as *const std::ffi::c_void, body.len() as u32, body.len() as u32, 0)
    };
    if sent == 0 {
        unsafe { WinHttpCloseHandle(req); WinHttpCloseHandle(connect); WinHttpCloseHandle(session); }
        return None;
    }
    if unsafe { WinHttpReceiveResponse(req, ptr::null_mut()) } == 0 {
        unsafe { WinHttpCloseHandle(req); WinHttpCloseHandle(connect); WinHttpCloseHandle(session); }
        return None;
    }
    let mut status = 0u32;
    let mut sz = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            &mut status as *mut u32 as *mut std::ffi::c_void,
            &mut sz,
            ptr::null_mut(),
        );
    }
    const MAX_BODY: usize = 2 * 1024 * 1024;
    let started = std::time::Instant::now();
    let total = std::time::Duration::from_millis(timeout_ms as u64 * 2);
    let mut body = Vec::new();
    loop {
        if started.elapsed() > total {
            unsafe { WinHttpCloseHandle(req); WinHttpCloseHandle(connect); WinHttpCloseHandle(session); }
            return None;
        }
        let mut avail = 0u32;
        if unsafe { WinHttpQueryDataAvailable(req, &mut avail) } == 0 || avail == 0 { break; }
        // 不信任服务端声明的可用字节数：单次最多读 64 KiB，避免恶意/异常大响应导致一次性大分配
        let want = (avail as usize).min(64 * 1024);
        if body.len() + want > MAX_BODY {
            unsafe { WinHttpCloseHandle(req); WinHttpCloseHandle(connect); WinHttpCloseHandle(session); }
            return None;
        }
        let mut chunk = vec![0u8; want];
        let mut read = 0u32;
        if unsafe { WinHttpReadData(req, chunk.as_mut_ptr() as *mut std::ffi::c_void, want as u32, &mut read) } == 0 || read == 0 {
            break;
        }
        if body.len() + read as usize > MAX_BODY {
            unsafe { WinHttpCloseHandle(req); WinHttpCloseHandle(connect); WinHttpCloseHandle(session); }
            return None;
        }
        chunk.truncate(read as usize);
        body.extend_from_slice(&chunk);
    }
    unsafe { WinHttpCloseHandle(req); WinHttpCloseHandle(connect); WinHttpCloseHandle(session); }
    Some(HttpResponse { status, body })
}

pub fn https_get(host: &str, path: &str, headers: &str, timeout_ms: u32) -> Option<HttpResponse> {
    http_request(host, 443, true, "GET", path, headers, &[], timeout_ms)
}

pub fn show_toast(title: &str, body: &str) -> bool {
    use windows::{
        core::HSTRING,
        UI::Notifications::{ToastNotification, ToastNotificationManager, ToastTemplateType},
    };
    let result = (|| -> windows::core::Result<()> {
        let doc = ToastNotificationManager::GetTemplateContent(ToastTemplateType::ToastText02)?;
        let nodes = doc.GetElementsByTagName(&HSTRING::from("text"))?;
        if nodes.Length()? < 2 { return Ok(()); }
        let t0 = nodes.Item(0)?;
        let t1 = nodes.Item(1)?;
        t0.AppendChild(&doc.CreateTextNode(&HSTRING::from(title))?)?;
        t1.AppendChild(&doc.CreateTextNode(&HSTRING::from(body))?)?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        // Windows PowerShell 5.1 与 PowerShell 7 的 AUMID 不同，逐个尝试
        for aumid in [
            r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe",
            r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\Microsoft.PowerShell\pwsh.exe",
        ] {
            let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid));
            if let Ok(n) = notifier {
                if n.Show(&toast).is_ok() { return Ok(()); }
            }
        }
        Ok(())
    })();
    result.is_ok()
}
