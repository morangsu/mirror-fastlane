//! exe 自带的配置窗口：用 Windows PowerShell 5.1 的 WinForms 弹窗（系统自带，无需额外运行库），
//! 读写与服务、扩展设置页**同一份** `config.json`：
//!   - 服务在运行时优先走 `GET/POST /config`（带 `X-MFL-Client` 鉴权），保存即热更新；
//!   - 服务不可达时自动回退为直接写本地配置文件（无 BOM UTF-8），下次启动生效。
//!
//! 双击已配置的 exe（或传 `--config-gui`）时由 main 调用：先确保服务在跑，再弹提示 toast，
//! 最后打开本窗口。

use std::path::Path;
use std::time::{Duration, Instant};

use crate::setup;

/// 配置窗口脚本模板（由 setup::run_powershell_ui 写成带 BOM 的临时 .ps1，
/// 用 `powershell.exe -STA -File` 运行；脚本较长，不能走 -EncodedCommand 的命令行长度上限）
const GUI_TEMPLATE: &str = include_str!("config_gui.ps1");

/// 渲染配置窗口脚本：把配置文件路径、端口与程序路径替换成字面量。
pub fn build_config_gui_script(config_file: &Path, port: u16, exe_path: &Path) -> String {
    GUI_TEMPLATE
        .replace("__CONFIG_PATH__", &setup::ps_quote(&config_file.to_string_lossy()))
        .replace("__EXE_PATH__", &setup::ps_quote(&exe_path.to_string_lossy()))
        .replace("__PORT__", &port.to_string())
}

fn wait_port(port: u16, total_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(total_ms);
    loop {
        if setup::port_open(port) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// 确保本机服务在监听指定端口；返回「是否是本次调用启动的」。
/// 优先让计划任务按普通权限拉起（与开机自启同一入口）；计划任务不可用时直接以
/// `--service` 拉起子进程（独立常驻，不随本窗口退出）。
pub fn ensure_service_running(exe: &Path, task_name: &str, port: u16, log_file: &Path) -> bool {
    if setup::port_open(port) {
        return false;
    }
    let task_q = setup::ps_quote(task_name);
    let script = format!(
        "try {{ Start-ScheduledTask -TaskName {} -ErrorAction Stop; exit 0 }} catch {{ exit 1 }}",
        task_q
    );
    if setup::run_powershell(&script) == Some(0) {
        crate::log(log_file, "UI 服务启动：已请求计划任务启动");
        if wait_port(port, 5000) {
            return true;
        }
    }
    let child = crate::gopeed::launch_process(exe, Some("--service"));
    crate::log(
        log_file,
        &format!("UI 服务启动：计划任务未生效，直接拉起子进程 pid={:?}", child),
    );
    wait_port(port, 5000)
}

/// 打开配置窗口并等待关闭；返回进程退出码（0 = 正常关闭）。
pub fn open_config_window(config_file: &Path, port: u16, exe_path: &Path) -> i32 {
    let script = build_config_gui_script(config_file, port, exe_path);
    match setup::run_powershell_ui(&script) {
        Some(0) => 0,
        Some(code) => {
            setup::show_info(&format!(
                "配置窗口异常退出（代码 {}）。\n可改用扩展设置页的「本机服务配置」，或直接编辑：\n{}",
                code,
                config_file.display()
            ));
            code as i32
        }
        None => {
            setup::show_info(&format!(
                "无法打开配置窗口（未找到 PowerShell）。\n可改用扩展设置页的「本机服务配置」，或直接编辑：\n{}",
                config_file.display()
            ));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_renders_paths_with_quotes_and_port() {
        let p = Path::new(r"C:\O'Brien Dir\config.json");
        let e = Path::new(r"C:\O'Brien Dir\mirror-fastlane.exe");
        let s = build_config_gui_script(p, 19317, e);
        assert!(s.contains(r"$configPath = 'C:\O''Brien Dir\config.json'"));
        assert!(s.contains(r"$exePath = 'C:\O''Brien Dir\mirror-fastlane.exe'"));
        assert!(s.contains("$port = 19317"));
        assert!(!s.contains("__CONFIG_PATH__"));
        assert!(!s.contains("__EXE_PATH__"));
        assert!(!s.contains("__PORT__"));
        assert!(s.contains("X-MFL-Client"));
        assert!(s.contains("/config"));
        assert!(s.contains("/browsers"));
        assert!(s.contains("browserInstall"));
        assert!(s.contains("--apply-browsers"));
        assert!(s.contains("startupToast"));
        assert!(s.contains("gopeedPath"));
        assert!(s.contains("UTF8Encoding($false)"));
    }

    #[test]
    fn config_gui_script_has_no_powershell_syntax_errors() {
        let ps = setup::system32().join(r"WindowsPowerShell\v1.0\powershell.exe");
        if !ps.is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("mfl_guiparse_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = build_config_gui_script(&dir.join("config.json"), 19317, &dir.join("mirror-fastlane.exe"));
        let file = dir.join("config_gui.ps1");
        std::fs::write(&file, &script).unwrap();
        // 用 UTF-8 读取后再 ParseInput：Windows PowerShell 5.1 的 ParseFile 会把无 BOM 的 UTF-8 当 ANSI，
        // 中文被错误解码后报出一堆假语法错误；实际运行走 -EncodedCommand（UTF-16），不受此影响。
        let check = format!(
            "$src = Get-Content -Raw -LiteralPath {} -Encoding UTF8; $t=$null; $e=$null; [void][System.Management.Automation.Language.Parser]::ParseInput($src, [ref]$t, [ref]$e); if ($e -and $e.Count -gt 0) {{ $e | ForEach-Object {{ [Console]::Error.WriteLine($_.Message) }}; exit 1 }}; exit 0",
            setup::ps_quote(&file.to_string_lossy())
        );
        assert_eq!(setup::run_powershell(&check), Some(0), "generated config GUI PowerShell script has syntax errors");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
