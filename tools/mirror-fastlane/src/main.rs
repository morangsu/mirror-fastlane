#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use mirror_fastlane::{
    config::Config, discover_download_dir, intents::IntentStore, load_mirror_hosts, log,
    resolve_outbox_path, task, verify, webhook, State,
};

fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn has(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

fn main() {
    let here = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let download_dir = arg("--download-dir")
        .map(PathBuf::from)
        .unwrap_or_else(discover_download_dir);
    let outbox = arg("--outbox")
        .map(PathBuf::from)
        .unwrap_or_else(|| resolve_outbox_path(&download_dir, None));
    let state_file = arg("--state").map(PathBuf::from).unwrap_or_else(|| here.join("webhook-state.json"));
    let log_file = arg("--log").map(PathBuf::from).unwrap_or_else(|| here.join("webhook-listener.log"));
    let mirror_file = arg("--mirrors").map(PathBuf::from).unwrap_or_else(|| here.join("builtin-mirrors.json"));
    let token_file = arg("--token-file").map(PathBuf::from);
    let default_token_file = here.join("auth.txt");
    let no_net = has("--no-net");
    let no_notify = has("--no-notify");
    let config_file = arg("--config").map(PathBuf::from).unwrap_or_else(|| here.join("config.json"));
    let config = Config::load(&config_file);
    let intent_file = arg("--intents").map(PathBuf::from).unwrap_or_else(|| here.join("intents.json"));
    let port = arg("--port").and_then(|p| p.parse::<u16>().ok()).unwrap_or(config.port);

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
        return;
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
        config,
        intents: IntentStore::load(&intent_file),
        state: State::load(&state_file),
        gopeed_api_ok: Arc::new(AtomicBool::new(false)),
    };
    if let Err(e) = webhook::serve(ctx, port) {
        eprintln!("[Mirror Fastlane] 启动失败: {}", e);
        std::process::exit(1);
    }
}
