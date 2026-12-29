#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Mutex, RwLock};
use mirror_fastlane::{
    browser_ext::{self, EnvSnapshot},
    config::Config, config_gui, discover_download_dir, gopeed::resolve_gopeed_exe, intents::IntentStore,
    load_mirror_hosts, log, resolve_outbox_path, setup, task, verify, webhook, State,
};

fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn has(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

fn arg_all(name: &str) -> Vec<String> {
    let args: Vec<String> = std::env::args().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == name && i + 1 < args.len() {
            out.push(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

/// 显式转交：`mirror-fastlane.exe --enqueue <url> [--name x] [--header "K: V"]... [--source tag]`
/// 读取本机 client_secret 后 POST /dispatch（kind=generic）；供脚本或嗅探插件“外部程序调用”使用。
fn cli_enqueue(port: u16, secret: &str, url: &str, name: &str, headers: Vec<(String, String)>, source: &str) -> i32 {
    use std::io::{Read, Write};
    let mut hm = serde_json::Map::new();
    for (k, v) in headers {
        let k = k.trim();
        if k.is_empty() { continue; }
        hm.insert(k.to_string(), serde_json::Value::String(v.trim().to_string()));
    }
    let payload = serde_json::json!({
        "kind": "generic",
        "finalUrl": url,
        "name": name,
        "source": if source.trim().is_empty() { "cli" } else { source.trim() },
        "headers": hm,
        "ts": mirror_fastlane::now_ms(),
    });
    let body = payload.to_string();
    let req = format!(
        "POST /dispatch HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        port, secret, body.len(), body
    );
    let mut stream = match std::net::TcpStream::connect(("127.0.0.1", port)) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(30)));
    if stream.write_all(req.as_bytes()).is_err() { return 1; }
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    let ok = resp.starts_with("HTTP/1.1 200") && resp.contains("\"taskId\"");
    if !ok { eprintln!("enqueue failed: {}", resp.lines().next().unwrap_or("")); }
    if ok { 0 } else { 1 }
}

fn main() {
    let exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mirror-fastlane.exe"));
    let task_name = arg("--task-name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| setup::TASK_NAME.to_string());

    // 提权后的自举阶段：只部署、注册并启动计划任务，随后退出；服务由计划任务以普通权限运行
    if has("--setup-elevated") {
        let data_dir = arg("--data-dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| setup::default_data_dir(&exe_path));
        let source_exe = arg("--source-exe").map(PathBuf::from).unwrap_or_else(|| exe_path.clone());
        let user = arg("--user").unwrap_or_default();
        let parent_pid = arg("--parent-pid").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let user_local_appdata = arg("--user-localappdata");
        let user_appdata = arg("--user-appdata");
        let env_file = arg("--env-file");
        std::process::exit(setup::run_elevated(
            &data_dir,
            &source_exe,
            &task_name,
            &user,
            parent_pid,
            user_local_appdata,
            user_appdata,
            env_file,
        ));
    }

    let data_dir = arg("--data-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| setup::default_data_dir(&exe_path));

    let download_dir = arg("--download-dir")
        .map(PathBuf::from)
        .unwrap_or_else(discover_download_dir);
    let outbox = arg("--outbox")
        .map(PathBuf::from)
        .unwrap_or_else(|| resolve_outbox_path(&download_dir, None));
    let state_file = arg("--state").map(PathBuf::from).unwrap_or_else(|| data_dir.join("webhook-state.json"));
    let log_file = arg("--log").map(PathBuf::from).unwrap_or_else(|| data_dir.join("webhook-listener.log"));
    let mirror_file = arg("--mirrors").map(PathBuf::from).unwrap_or_else(|| data_dir.join("builtin-mirrors.json"));
    let token_file = arg("--token-file").map(PathBuf::from);
    let default_token_file = data_dir.join("auth.txt");
    let no_net = has("--no-net");
    let no_notify = has("--no-notify");
    let config_file = arg("--config").map(PathBuf::from).unwrap_or_else(|| data_dir.join("config.json"));
    let config = Config::load(&config_file);

    // 配置窗口离线/提权辅助：导出当前用户+系统环境变量快照
    if has("--dump-env") {
        let Some(out) = arg("--dump-env") else { std::process::exit(1); };
        let env = EnvSnapshot::capture_local();
        std::process::exit(if env.save_file(Path::new(&out)).is_ok() { 0 } else { 1 });
    }
    // 配置窗口离线探测：把浏览器实例与扩展状态写成 JSON 文件
    if has("--dump-browsers") {
        let Some(out) = arg("--dump-browsers") else { std::process::exit(1); };
        let env_file = arg("--env-file");
        let rep = browser_ext::inspect_from_env(&config, env_file.as_deref().map(Path::new));
        let payload = serde_json::json!({
            "ok": true,
            "wantedVersion": rep.wanted_version,
            "updatedAt": rep.updated_at,
            "instances": rep.instances,
        });
        let ok = serde_json::to_string(&payload)
            .ok()
            .and_then(|txt| std::fs::write(&out, txt).ok())
            .is_some();
        std::process::exit(if ok { 0 } else { 1 });
    }
    // 配置窗口保存浏览器勾选后以管理员身份应用策略（写入/移除 HKLM 策略）
    if has("--apply-browsers") {
        let eff_data_dir = arg("--data-dir")
            .map(PathBuf::from)
            .or_else(|| config_file.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| data_dir.clone());
        let eff_log = arg("--log")
            .map(PathBuf::from)
            .unwrap_or_else(|| eff_data_dir.join("webhook-listener.log"));
        if !setup::is_elevated() {
            log(&eff_log, "SETUP apply-browsers aborted: process is not elevated");
            std::process::exit(5);
        }
        let env_file = arg("--env-file");
        let env = EnvSnapshot::load_or_capture(env_file.as_deref().map(Path::new));
        let cfg = Config::load(&config_file);
        let report = browser_ext::apply_from_env(&cfg, &env, &eff_log);
        setup::write_extensions_status(&eff_data_dir, &report, &eff_log);
        log(
            &eff_log,
            &format!("SETUP apply-browsers done instances={} notes={}", report.instances.len(), report.notes.join(" | ")),
        );
        std::process::exit(0);
    }
    let intent_file = arg("--intents").map(PathBuf::from).unwrap_or_else(|| data_dir.join("intents.json"));
    let port = arg("--port").and_then(|p| p.parse::<u16>().ok()).unwrap_or(config.port);

    // 显式转交（generic）：不启动服务、不打开配置窗口，直接 POST 到正在运行的本机服务
    if let Some(target) = arg("--enqueue") {
        let mut headers = Vec::new();
        for raw in arg_all("--header") {
            if let Some((k, v)) = raw.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let name = arg("--name").unwrap_or_else(|| {
            target.split('/').next_back().unwrap_or("download").to_string()
        });
        let source = arg("--source").unwrap_or_else(|| "cli".to_string());
        let code = cli_enqueue(port, config.client_secret.trim(), &target, &name, headers, &source);
        std::process::exit(code);
    }

    let dirs = vec![download_dir.clone()];
    let removed = task::clear_stale_tasks(&dirs, 7);
    if removed > 0 { log(&log_file, &format!("清理了 {} 个过期任务文件", removed)); }

    if let Some(target) = arg("--verify") {
        let r = verify::verify_explicit_path(
            Path::new(&target), &dirs, &outbox, token_file.as_deref(),
            &default_token_file, &log_file, no_net, no_notify,
        );
        if let Some(o) = r {
            log(&log_file, &format!("{} {} ({})", target, o.actual, o.trust.verdict));
        }
        return;
    }
    if has("--scan-tasks") {
        let n = verify::verify_pending_tasks(
            &dirs, &outbox, token_file.as_deref(), &default_token_file, &log_file, no_net, no_notify,
        );
        log(&log_file, &format!("processed {} pending tasks", n));
        return;
    }
    if has("--print-config") {
        println!("download_dir={}", download_dir.display());
        println!("outbox={}", outbox.display());
        println!("mirrors={}", load_mirror_hosts(&mirror_file).len());
        println!("direct_mode={}", config.direct_mode);
        println!("token_configured={}", config.token_configured());
        println!("gopeed_api_url={}", config.gopeed_api_url);
        println!("gopeed_auto_launch={}", config.gopeed_auto_launch);
        println!("gopeed_auto_exit={}", config.gopeed_auto_exit);
        println!("startup_toast={}", config.startup_toast);
        println!("gopeed_exe={}", resolve_gopeed_exe(&config.gopeed_path)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "<not found>".into()));
        return;
    }
    // 诊断：直接弹一次启动提示 toast（用于验证提示样式；不影响服务）
    if has("--toast-test") {
        mirror_fastlane::toast::show_blocking("Mirror Fastlane", "服务已启动，正在后台运行");
        return;
    }

    // —— 首次运行自举 ——
    // 由任务计划程序拉起的进程（父进程 svchost.exe 等）和 `--service` 永不提权，
    // 按现有配置直接以当前（普通）权限运行；手动双击/运行且尚未配置完成时走一次提权安装。
    let from_task = setup::launched_by_task_scheduler();
    let service_mode = has("--service");
    let custom_paths = ["--config", "--state", "--log", "--mirrors", "--intents", "--token-file", "--outbox"]
        .iter()
        .any(|a| has(a));
    if !service_mode && !from_task && !has("--no-setup") && !custom_paths {
        if !setup::is_setup_complete(&data_dir, &exe_path, &task_name) {
            std::process::exit(setup::bootstrap(&data_dir, &config_file, &exe_path, &task_name));
        }
        // 双击 exe 或显式 `--config-gui`：确保服务在跑 → 可关闭的启动 toast → 打开配置窗口
        if (has("--config-gui") || setup::parent_is_explorer()) && !has("--no-ui") {
            let started = config_gui::ensure_service_running(&exe_path, &task_name, port, &log_file);
            let running = setup::port_open(port);
            let cfg = Config::load(&config_file);
            if cfg.startup_toast {
                let body = if !running {
                    "服务未能启动，请检查计划任务或日志"
                } else if started {
                    "服务已启动，正在后台运行"
                } else {
                    "服务已在后台运行"
                };
                mirror_fastlane::toast::show("Mirror Fastlane", body);
            }
            config_gui::open_config_window(&config_file, port, &exe_path);
            return;
        }
        if setup::port_open(port) {
            log(&log_file, &format!("服务已在运行（127.0.0.1:{} 已被监听），本次不重复启动", port));
            return;
        }
    }

    // 服务重启后无法确认旧 PID 仍由本服务拉起（也可能遇到 PID 复用），
    // 因此不接管上次遗留的 Gopeed 进程，避免误结束用户手动打开的程序。
    let mut initial_state = State::load(&state_file);
    if initial_state.managed_pid != 0 {
        initial_state.managed_pid = 0;
        initial_state.managed_since = 0;
        initial_state.save(&state_file);
    }

    let ctx = webhook::Context {
        download_dir,
        outbox,
        state_file: state_file.clone(),
        intent_file: intent_file.clone(),
        log_file,
        token_file,
        default_token_file,
        mirror_hosts: load_mirror_hosts(&mirror_file),
        no_net,
        no_notify,
        config_file,
        config: RwLock::new(config),
        intents: Mutex::new(IntentStore::load(&intent_file)),
        state: Mutex::new(initial_state),
        gopeed_api_ok: AtomicBool::new(false),
        dispatch_active: AtomicUsize::new(0),
    };
    // 把“镜像清单来自哪”写进启动日志，独立部署缺清单时便于排查
    if !Path::new(&mirror_file).is_file() {
        log(&ctx.log_file, &format!("镜像清单 {} 缺失，已回退到内置白名单（{} 个域名）",
            mirror_file.display(), ctx.mirror_hosts.len()));
    }
    if let Err(_e) = webhook::serve(ctx, port) {
        std::process::exit(1);
    }
}
