use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use crate::config::Config;
use crate::intents::{Intent, IntentStore, ResultEntry};
use crate::{log, write_outbox_line, MirrorStat, RecentEvent, State};

const MAX_CONCURRENT: usize = 64;
const CLIENT_HEADER: &str = "x-mfl-client";
/// 拉起 Gopeed 后等待本机 API 就绪的上限；与扩展侧 /dispatch 的 25 秒超时配合
const GOPEED_LAUNCH_WAIT_MS: u64 = 8000;
/// 启动/结束 Gopeed 进程与巡检之间的互斥，避免并发点击拉起两份、或刚建任务就被巡检结束
static GOPEED_LIFECYCLE: Mutex<()> = Mutex::new(());

/// 统计正在处理中的 /dispatch 请求：有调度在途时不做空闲退出
struct DispatchGuard<'a>(&'a AtomicUsize);

impl<'a> DispatchGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_extension_origin(origin: &str) -> bool {
    origin.starts_with("chrome-extension://") || origin.starts_with("moz-extension://")
}

fn cors_for_origin(origin: Option<&str>) -> String {
    match origin {
        Some(o) if is_extension_origin(o) => format!(
            "Access-Control-Allow-Origin: {}\r\nVary: Origin\r\n\
             Access-Control-Allow-Private-Network: true\r\n\
             Access-Control-Allow-Headers: Content-Type, X-MFL-Client\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n",
            o
        ),
        _ => String::new(),
    }
}

fn secret_matches(expected: &str, got: &str) -> bool {
    if expected.is_empty() || got.len() != expected.len() { return false; }
    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(got.bytes()) { diff |= a ^ b; }
    diff == 0
}

fn allowed_final_url(url: &str, mirror_hosts: &[String]) -> bool {
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.len() > 4096 {
        return false;
    }
    let h = host_of(url);
    if h.is_empty() { return false; }
    matches!(h.as_str(), "github.com" | "codeload.github.com" | "raw.githubusercontent.com")
        || mirror_hosts.iter().any(|m| m == &h)
}

/// 换源重试只允许 GitHub 官方链接作为 origin，避免被用来让镜像请求任意地址
fn is_github_origin_url(url: &str) -> bool {
    let u = url.trim();
    if u.len() > 4096 || u.chars().any(|c| c.is_whitespace() || c.is_control()) { return false; }
    u.starts_with("https://github.com/")
        || u.starts_with("https://codeload.github.com/")
        || u.starts_with("https://raw.githubusercontent.com/")
}

/// 解析请求里的 originUrl：显式传入时必须是 GitHub 官方链接；
/// 旧版扩展没传时尝试从 finalUrl（可能是镜像前缀 + 官方原链）里还原。
fn resolve_origin_url(final_url: &str, origin: &str) -> Result<String, &'static str> {
    let o = origin.trim();
    if !o.is_empty() {
        if !is_github_origin_url(o) { return Err("originUrl must be a GitHub URL"); }
        return Ok(o.to_string());
    }
    for marker in ["/https://github.com/", "/https://codeload.github.com/", "/https://raw.githubusercontent.com/"] {
        if let Some(idx) = final_url.find(marker) {
            let cand = &final_url[idx + 1..];
            if is_github_origin_url(cand) { return Ok(cand.to_string()); }
        }
    }
    if is_github_origin_url(final_url) { return Ok(final_url.to_string()); }
    Ok(String::new())
}

fn header_of(head: &str, name: &str) -> Option<String> {
    head.lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case(name) { Some(v.trim().to_string()) } else { None }
        })
}

pub fn host_of(url: &str) -> String {
    let s = url.split("://").nth(1).unwrap_or("");
    let host = s.split('/').next().unwrap_or("");
    let host = host.split('@').last().unwrap_or("");
    host.split(':').next().unwrap_or("").to_ascii_lowercase().to_string()
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WebhookTask {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub meta: TaskMeta,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TaskMeta {
    #[serde(default)]
    pub req: TaskReq,
    #[serde(default)]
    pub opts: TaskOpts,
    #[serde(default)]
    pub res: TaskRes,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TaskReq {
    #[serde(default, alias = "rawUrl")]
    pub raw_url: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TaskOpts {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TaskRes {
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub files: Vec<TaskResFile>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TaskResFile {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebhookEvent {
    pub event: String,
    #[serde(default)]
    pub time: i64,
    #[serde(default)]
    pub payload: WebhookPayload,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WebhookPayload {
    #[serde(default)]
    pub task: Option<WebhookTask>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DispatchRequest {
    #[serde(default)]
    pub final_url: String,
    #[serde(default, alias = "finalUrl")]
    pub final_url_camel: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub expected: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default, alias = "assetId")]
    pub asset_id: i64,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub ts: i64,
    /// `github`（缺省）= 镜像 + 哈希校验；`generic` = 通用下载
    #[serde(default)]
    pub kind: String,
    /// generic 下载透传的请求头（只允许白名单键，服务端再次校验）
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// GitHub 官方原始链接（finalUrl 是镜像 URL 时用于失败换源重建）
    #[serde(default, alias = "originUrl")]
    pub origin_url: String,
    /// 候选镜像 base（按健康分排序）
    #[serde(default)]
    pub mirrors: Vec<String>,
}

impl DispatchRequest {
    fn url(&self) -> &str {
        if !self.final_url.is_empty() { &self.final_url } else { &self.final_url_camel }
    }
}

pub struct Context {
    pub download_dir: PathBuf,
    pub outbox: PathBuf,
    pub state_file: PathBuf,
    pub intent_file: PathBuf,
    pub log_file: PathBuf,
    pub token_file: Option<PathBuf>,
    pub default_token_file: PathBuf,
    pub mirror_hosts: Vec<String>,
    pub no_net: bool,
    pub no_notify: bool,
    /// config.json 路径：/config 保存后写回这里，与 exe 配置窗口/手工编辑共用同一份文件
    pub config_file: PathBuf,
    /// 运行期配置：/config 保存后在锁内热更新，下一次读取即生效（无需重启服务）
    pub config: RwLock<Config>,
    /// 意图表与状态各自加锁：网络请求、回源与 SHA-256 都在锁外执行，
    /// 避免一次慢下载把 /status、/result 和下一次下载全串行住。
    pub intents: Mutex<IntentStore>,
    pub state: Mutex<State>,
    pub gopeed_api_ok: AtomicBool,
    /// 正在处理中的 /dispatch 数量（含等待 Gopeed 启动的冷启动阶段）
    pub dispatch_active: AtomicUsize,
}

impl Context {
    /// 当前生效配置的快照（字段少，克隆开销可忽略，也避免持锁跨网络调用）
    pub fn cfg(&self) -> Config {
        self.config.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn emit(&self, title: &str, body: &str) {
        crate::verify::notify(self.no_notify, title, body);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_intents(&self) -> std::sync::MutexGuard<'_, IntentStore> {
        self.intents.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn peek_intent(&self, task_id: &str) -> Option<Intent> {
        self.lock_intents().intents.get(task_id).cloned()
    }
}

pub fn task_file_path(task: &WebhookTask) -> Option<PathBuf> {
    let dir = task.meta.opts.path.trim();
    let name = task.meta.opts.name.trim();
    let fallback_name = task.meta.res.files.first().map(|f| f.name.trim()).unwrap_or("");
    let name = if !name.is_empty() { name } else if !fallback_name.is_empty() { fallback_name } else if !task.name.is_empty() { task.name.trim() } else { "" };
    if dir.is_empty() || name.is_empty() { return None; }
    Some(PathBuf::from(dir).join(crate::clean_outbox_field(name)))
}

fn response(status: &str, body: &str, cors: &str, extra: &str) -> Vec<u8> {
    format!("HTTP/1.1 {}\r\n{}{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        status, cors, extra, body.len(), body).into_bytes()
}

fn json_ok(v: &impl serde::Serialize, cors: &str) -> Vec<u8> {
    response("200 OK", &serde_json::to_string(v).unwrap_or_else(|_| "{}".into()), cors, "Content-Type: application/json\r\n")
}

fn json_err(status: &str, msg: &str, cors: &str) -> Vec<u8> {
    let body = format!("{{\"error\":\"{}\"}}", msg.replace('"', "'"));
    response(status, &body, cors, "Content-Type: application/json\r\n")
}

fn gopeed_target(base: &str) -> Option<(String, u16)> {
    let host = host_of(base);
    if host != "127.0.0.1" && host != "localhost" { return None; }
    let port = base.split("://").nth(1).unwrap_or("")
        .split('/').next().unwrap_or("")
        .split(':').nth(1).and_then(|p| p.parse::<u16>().ok()).unwrap_or(9999);
    Some((host, port))
}

fn gopeed_api_timeout(
    ctx: &Context, method: &str, path: &str, body: &[u8], timeout_ms: u32,
) -> Option<(u32, serde_json::Value)> {
    let cfg = ctx.cfg();
    let (host, port) = gopeed_target(&cfg.gopeed_api_url)?;
    let mut headers = format!("X-Api-Token: {}\r\n", cfg.resolved_api_token());
    if !body.is_empty() { headers.push_str("Content-Type: application/json\r\n"); }
    let r = crate::platform::http_request(&host, port, false, method, path, &headers, body, timeout_ms)?;
    let v = serde_json::from_slice::<serde_json::Value>(&r.body).ok()?;
    Some((r.status, v))
}

fn gopeed_api(ctx: &Context, method: &str, path: &str, body: &[u8]) -> Option<(u32, serde_json::Value)> {
    gopeed_api_timeout(ctx, method, path, body, 6000)
}

/// 创建 Gopeed 任务：带 checksum 的 opts 失败时退回不带 checksum 的 opts（兼容不接受该字段的旧版/异常响应）
fn gopeed_create_task(
    ctx: &Context, rid: &str, opts_json: &str, plain_opts: &str,
) -> Option<(u32, serde_json::Value)> {
    let body = format!("{{\"rid\":{},\"opts\":{}}}",
        serde_json::to_string(rid).unwrap_or_default(), opts_json);
    let first = gopeed_api(ctx, "POST", "/api/v1/tasks", body.as_bytes());
    let ok = matches!(&first, Some((st, v))
        if (200..300).contains(st) && v.get("code").and_then(|c| c.as_i64()) == Some(0));
    if ok || opts_json == plain_opts { return first; }
    log(&ctx.log_file, "GOPEED create with checksum failed, retry without checksum");
    let body2 = format!("{{\"rid\":{},\"opts\":{}}}",
        serde_json::to_string(rid).unwrap_or_default(), plain_opts);
    gopeed_api(ctx, "POST", "/api/v1/tasks", body2.as_bytes())
}

fn gopeed_probe_ok(ctx: &Context, timeout_ms: u32) -> bool {
    let ok = matches!(
        gopeed_api_timeout(ctx, "GET", "/api/v1/info", &[], timeout_ms),
        Some((st, ref v)) if (200..300).contains(&st)
            && v.get("code").and_then(|c| c.as_i64()) == Some(0)
    );
    if !ok { ctx.gopeed_api_ok.store(false, Ordering::Relaxed); }
    ok
}

fn wait_gopeed_api(ctx: &Context, total_ms: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_millis(total_ms);
    loop {
        if gopeed_probe_ok(ctx, 800) {
            ctx.gopeed_api_ok.store(true, Ordering::Relaxed);
            return true;
        }
        if std::time::Instant::now() >= deadline { return false; }
        thread::sleep(Duration::from_millis(250));
    }
}

/// 确保 Gopeed API 可用：在线直接返回；不在线时按配置以 `--hidden` 拉起并等待就绪。
/// 只拉起本服务配置/注册表指向的 gopeed.exe；已有 Gopeed 进程时绝不重复启动，
/// 以免用户手动开的实例被第二个进程/端口冲突干扰。
fn ensure_gopeed_ready(ctx: &Context) -> Result<(), &'static str> {
    if gopeed_probe_ok(ctx, 1000) {
        ctx.gopeed_api_ok.store(true, Ordering::Relaxed);
        return Ok(());
    }
    if !ctx.cfg().gopeed_auto_launch {
        return Err("gopeed-offline");
    }
    let _guard = GOPEED_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    if gopeed_probe_ok(ctx, 1000) {
        ctx.gopeed_api_ok.store(true, Ordering::Relaxed);
        return Ok(());
    }

    let managed_pid = {
        let st = ctx.lock_state();
        st.managed_pid
    };
    let pid;
    let launched_now;
    if managed_pid != 0 && crate::gopeed::is_gopeed_process(managed_pid) {
        pid = managed_pid;
        launched_now = false;
    } else {
        if managed_pid != 0 {
            let mut st = ctx.lock_state();
            if st.managed_pid == managed_pid {
                st.managed_pid = 0;
                st.managed_since = 0;
                st.save(&ctx.state_file);
            }
        }
        if crate::gopeed::any_gopeed_process() {
            // 已有 Gopeed（例如用户手动打开、或 API 服务未开启）：等一小会儿，不重复拉起
            if wait_gopeed_api(ctx, 2000) { return Ok(()); }
            log(&ctx.log_file, "GOPEED launch skipped: process exists but API unreachable (check TCP API & token)");
            return Err("gopeed-api-unreachable");
        }
        // 拉起前先把 config.json 的 API/令牌/Webhook 写入 Gopeed 数据库（Gopeed 未运行，离线改写安全），
        // 这样即使 Gopeed 之前未开启 TCP API，本次启动后也能直接可用
        let cfg_now = ctx.cfg();
        let prep = crate::gopeed_setup::ensure_configured(&cfg_now, &ctx.log_file);
        if prep.status == "configured" {
            log(&ctx.log_file, &format!("GOPEED pre-launch config synced db={}", prep.db_path.as_deref().unwrap_or("<none>")));
        } else if prep.status == "failed" {
            log(&ctx.log_file, &format!("GOPEED pre-launch config sync failed: {}", prep.message));
        }
        let Some(exe) = crate::gopeed::resolve_gopeed_exe(&cfg_now.gopeed_path) else {
            log(&ctx.log_file, "GOPEED launch failed: gopeed.exe not found (set gopeed_path in config.json)");
            return Err("gopeed-path-not-found");
        };
        let Some(new_pid) = crate::gopeed::launch_hidden(&exe) else {
            log(&ctx.log_file, &format!("GOPEED launch failed: {}", exe.display()));
            return Err("gopeed-launch-failed");
        };
        pid = new_pid;
        launched_now = true;
        {
            let mut st = ctx.lock_state();
            st.managed_pid = pid;
            st.managed_since = crate::now_ms();
            st.save(&ctx.state_file);
        }
        log(&ctx.log_file, &format!("GOPEED launched pid={} exe={}", pid, exe.display()));
    }

    let started = std::time::Instant::now();
    if wait_gopeed_api(ctx, GOPEED_LAUNCH_WAIT_MS) {
        log(&ctx.log_file, &format!("GOPEED ready pid={} after {}ms", pid, started.elapsed().as_millis()));
        return Ok(());
    }
    ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
    log(&ctx.log_file, &format!("GOPEED start timeout pid={} after {}ms", pid, GOPEED_LAUNCH_WAIT_MS));
    if launched_now {
        let dead = crate::gopeed::terminate_process(pid);
        {
            let mut st = ctx.lock_state();
            if st.managed_pid == pid {
                st.managed_pid = 0;
                st.managed_since = 0;
                st.save(&ctx.state_file);
            }
        }
        log(&ctx.log_file, &format!("GOPEED launch cleanup pid={} terminated={}", pid, dead));
        // 首次启动的 Gopeed 刚创建好默认数据库（API 默认关闭）：立刻离线写入配置，
        // 让用户下一次点击下载无需等待/无需手动设置
        let cfg_after = ctx.cfg();
        let rep = crate::gopeed_setup::ensure_configured(&cfg_after, &ctx.log_file);
        if rep.ok() {
            log(&ctx.log_file, &format!("GOPEED 首次启动后已自动写入配置 status={}，下次下载将直接可用", rep.status));
        }
    }
    Err("gopeed-start-timeout")
}

/// 返回仍存活且由本服务拉起的 Gopeed PID；不在托管、已退出、有调度在途时返回 None。
fn managed_live_pid(ctx: &Context) -> Option<u32> {
    if !ctx.cfg().gopeed_auto_exit { return None; }
    let pid = ctx.lock_state().managed_pid;
    if pid == 0 { return None; }
    if ctx.dispatch_active.load(Ordering::SeqCst) > 0 { return None; }
    if !crate::gopeed::is_gopeed_process(pid) {
        let mut st = ctx.lock_state();
        if st.managed_pid == pid {
            st.managed_pid = 0;
            st.managed_since = 0;
            st.save(&ctx.state_file);
        }
        return None;
    }
    Some(pid)
}

/// 若 Gopeed 是本服务拉起且没有未完成任务，就结束它。只处理托管进程，
/// 用户手动启动的 Gopeed、或并非所有任务都到终态时一律不动。
pub fn maybe_exit_idle_gopeed(ctx: &Context, reason: &str) {
    if !ctx.cfg().gopeed_auto_exit { return; }
    let _guard = GOPEED_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pid) = managed_live_pid(ctx) else { return };
    let idle = match gopeed_api(ctx, "GET", "/api/v1/tasks", &[]) {
        Some((st, v)) if (200..300).contains(&st) => crate::gopeed::classify_tasks_response(&v),
        _ => return, // API 不可达时无法确认空闲，留给下一轮巡检
    };
    if idle != crate::gopeed::IdleState::Idle { return; }
    // 查询任务列表期间可能有新的下载调度进来
    if ctx.dispatch_active.load(Ordering::SeqCst) > 0 { return; }
    if managed_live_pid(ctx) != Some(pid) { return; }
    let dead = crate::gopeed::terminate_process(pid);
    if dead {
        let mut st = ctx.lock_state();
        if st.managed_pid == pid {
            st.managed_pid = 0;
            st.managed_since = 0;
            st.save(&ctx.state_file);
        }
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
    }
    log(&ctx.log_file, &format!("GOPEED auto-exit pid={} reason={} terminated={}", pid, reason, dead));
}

fn spawn_idle_exit_check(ctx: &Arc<Context>, delay_ms: u64, reason: &'static str) {
    if !ctx.cfg().gopeed_auto_exit { return; }
    if ctx.lock_state().managed_pid == 0 { return; }
    let ctx = ctx.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(delay_ms));
        maybe_exit_idle_gopeed(&ctx, reason);
    });
}

const DISPATCH_BODY_MAX: usize = 64 * 1024;
const GENERIC_HEADER_MAX: usize = 16;
const GENERIC_HEADER_BYTES_MAX: usize = 8192;

/// 通用下载 URL 校验：仅 https、无凭据、公网主机（与扩展侧 core.js 语义一致）
fn validate_generic_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty() || url.len() > 4096 { return Err("invalid url length"); }
    if !url.starts_with("https://") { return Err("generic url must be https"); }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) { return Err("invalid url characters"); }
    let rest = &url[8..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() { return Err("missing host"); }
    if authority.contains('@') { return Err("url credentials not allowed"); }
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        let Some(end) = stripped.find(']') else { return Err("bad ipv6 host"); };
        &stripped[..end]
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let h_raw = host.to_ascii_lowercase();
    // 去掉尾部的点，防止 localhost. / *.local. / 127.0.0.1. 绕过
    let h = h_raw.trim_end_matches('.').to_string();
    if h.is_empty() { return Err("missing host"); }
    if h.split('.').any(|l| l.is_empty()) { return Err("invalid host"); }
    if h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local") || h == "0.0.0.0" {
        return Err("private host not allowed");
    }
    if h.contains(':') {
        if h == "::" || h == "::1" || h.starts_with("fc") || h.starts_with("fd")
            || h.starts_with("fe8") || h.starts_with("fe9") || h.starts_with("fea") || h.starts_with("feb")
            || h.starts_with("::ffff:")
        {
            return Err("private host not allowed");
        }
        return Ok(());
    }
    // 数字/十六进制简写（127.1、0x7f.0.0.1、0177.0.0.1、2130706433 等）：只接受严格四段十进制 IPv4
    let labels: Vec<&str> = h.split('.').collect();
    let numericish = labels.iter().all(|l| {
        !l.is_empty()
            && (l.chars().all(|c| c.is_ascii_digit())
                || (l.starts_with("0x") && l.len() > 2 && l[2..].chars().all(|c| c.is_ascii_hexdigit())))
    });
    if numericish {
        if labels.len() != 4 { return Err("invalid ipv4 host"); }
        let mut oct = [0u16; 4];
        for (i, l) in labels.iter().enumerate() {
            if !l.chars().all(|c| c.is_ascii_digit()) { return Err("invalid ipv4 host"); }
            if l.len() > 1 && l.starts_with('0') { return Err("invalid ipv4 host"); }
            let Ok(n) = l.parse::<u16>() else { return Err("invalid ipv4 host") };
            if n > 255 { return Err("invalid ipv4 host"); }
            oct[i] = n;
        }
        let (a, b) = (oct[0], oct[1]);
        if a == 0 || a == 10 || a == 127
            || (a == 169 && b == 254)
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 100 && (64..=127).contains(&b))
        {
            return Err("private host not allowed");
        }
        return Ok(());
    }
    if !h.contains('.') { return Err("invalid host"); }
    Ok(())
}

fn canonical_header_name(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "cookie" => Some("Cookie"),
        "referer" => Some("Referer"),
        "authorization" => Some("Authorization"),
        "user-agent" => Some("User-Agent"),
        "accept" => Some("Accept"),
        "accept-language" => Some("Accept-Language"),
        _ => None,
    }
}

/// 白名单请求头清洗：未知键/换行/超长/超量整单拒绝（400），不静默丢弃伪造头
fn sanitize_generic_headers(raw: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, &'static str> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut total = 0usize;
    for (k, v) in raw {
        let Some(canon) = canonical_header_name(k) else { return Err("header not allowed"); };
        let val = v.trim();
        if val.is_empty() || val.len() > 4096 || val.chars().any(|c| c.is_control()) {
            return Err("invalid header value");
        }
        if out.len() >= GENERIC_HEADER_MAX || total + val.len() > GENERIC_HEADER_BYTES_MAX {
            return Err("too many headers");
        }
        out.insert(canon.to_string(), val.to_string());
        total += val.len();
    }
    Ok(out)
}

/// 通用下载（非 GitHub 站点）：校验 URL/请求头后调用 Gopeed，意图标记 kind=generic（完成不做哈希）
fn handle_dispatch_generic(ctx: &Context, req: &DispatchRequest, cors: &str) -> Vec<u8> {
    let cfg = ctx.cfg();
    let url = req.url().trim().to_string();
    if let Err(why) = validate_generic_url(&url) {
        log(&ctx.log_file, &format!("DISPATCH generic rejected url: {}", why));
        return json_err("400 Bad Request", why, cors);
    }
    let headers = match sanitize_generic_headers(&req.headers) {
        Ok(h) => h,
        Err(why) => {
            log(&ctx.log_file, &format!("DISPATCH generic rejected header: {}", why));
            return json_err("400 Bad Request", why, cors);
        }
    };
    if !req.expected.trim().is_empty() {
        return json_err("400 Bad Request", "expected hash not allowed for generic", cors);
    }
    let source: String = req.source.chars().filter(|c| !c.is_control()).take(32).collect();
    let req_name_raw: String = req.name.chars().filter(|c| !c.is_control()).collect();
    let req_name: String = req_name_raw.trim().chars().take(240).collect();
    let dl_dir = if cfg.download_dir.trim().is_empty() {
        ctx.download_dir.to_string_lossy().to_string()
    } else { cfg.download_dir.clone() };

    if let Err(reason) = ensure_gopeed_ready(ctx) {
        log(&ctx.log_file, &format!("DISPATCH generic aborted: {} (gopeed not ready)", reason));
        return json_err("502 Bad Gateway", reason, cors);
    }

    // 请求头为空时保持旧的 resolve 形状；有请求头时按 Gopeed HTTP ReqExtra 结构附带
    let mut req_obj = serde_json::json!({ "url": url.clone() });
    if !headers.is_empty() {
        let mut h = headers.clone();
        h.insert("Accept-Encoding".into(), "identity".into());
        req_obj["extra"] = serde_json::json!({ "method": "GET", "header": h });
    }
    let resolve_body = serde_json::json!({
        "req": req_obj,
        "opts": { "path": dl_dir },
    }).to_string();
    let Some((st, rv)) = gopeed_api(ctx, "POST", "/api/v1/resolve", resolve_body.as_bytes()) else {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed resolve failed", cors);
    };
    if st < 200 || st >= 300 || rv.get("code").and_then(|c| c.as_i64()) != Some(0) {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed resolve error", cors);
    }
    let Some(rid) = rv.get("data").and_then(|d| d.get("id")).and_then(|i| i.as_str()).map(|s| s.to_string()) else {
        return json_err("502 Bad Gateway", "gopeed resolve missing rid", cors);
    };
    let resolved_name = rv.get("data").and_then(|d| d.get("res")).and_then(|r| r.get("files"))
        .and_then(|f| f.as_array()).and_then(|a| a.first())
        .and_then(|f| f.get("name")).and_then(|n| n.as_str()).unwrap_or("").to_string();
    let name = if !req_name.is_empty() {
        crate::clean_outbox_field(&req_name)
    } else if !resolved_name.is_empty() {
        crate::clean_outbox_field(&resolved_name)
    } else {
        url.rsplit('/').next().unwrap_or("download").to_string()
    };

    let opts = serde_json::json!({ "path": dl_dir }).to_string();
    let task_body = serde_json::json!({ "rid": rid, "opts": serde_json::from_str::<serde_json::Value>(&opts).unwrap_or(serde_json::json!({})) }).to_string();
    let Some((st, cv)) = gopeed_api(ctx, "POST", "/api/v1/tasks", task_body.as_bytes()) else {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed create task failed", cors);
    };
    if st < 200 || st >= 300 || cv.get("code").and_then(|c| c.as_i64()) != Some(0) {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed create task error", cors);
    }
    let Some(task_id) = cv.get("data").and_then(|d| d.as_str()).map(|s| s.to_string()) else {
        return json_err("502 Bad Gateway", "gopeed create task missing id", cors);
    };
    ctx.gopeed_api_ok.store(true, Ordering::Relaxed);

    {
        let mut store = ctx.lock_intents();
        store.put(Intent {
            task_id: task_id.clone(), name: name.clone(), url: url.clone(),
            expected: String::new(), source: source.clone(),
            repo: String::new(), tag: String::new(), asset_id: 0, size: req.size,
            ts: if req.ts > 0 { req.ts } else { crate::now_ms() },
            kind: "generic".into(),
            origin_url: String::new(), mirrors: Vec::new(), attempt: 0,
        });
        store.save(&ctx.intent_file);
    }
    log(&ctx.log_file, &format!(
        "DISPATCH generic ok task_id={} source={} headers={}",
        task_id, source, headers.len()
    ));
    json_ok(&serde_json::json!({"taskId": task_id, "name": name}), cors)
}

fn handle_dispatch(ctx: &Context, raw: &str, cors: &str) -> Vec<u8> {
    if raw.len() > DISPATCH_BODY_MAX {
        return json_err("413 Payload Too Large", "dispatch body too large", cors);
    }
    let cfg = ctx.cfg();
    if !cfg.direct_mode || !cfg.token_configured() {
        return json_err("403 Forbidden", "direct mode disabled", cors);
    }
    // 从校验载荷到创建任务结束都算“调度在途”，期间不允许空闲退出结束 Gopeed
    let _dispatch = DispatchGuard::new(&ctx.dispatch_active);
    let Ok(req) = serde_json::from_str::<DispatchRequest>(raw) else {
        return json_err("400 Bad Request", "invalid dispatch payload", cors);
    };
    let kind = req.kind.trim().to_ascii_lowercase();
    if kind == "generic" {
        return handle_dispatch_generic(ctx, &req, cors);
    } else if !kind.is_empty() && kind != "github" {
        return json_err("400 Bad Request", "unknown dispatch kind", cors);
    }
    let url = req.url().trim();
    if !allowed_final_url(url, &ctx.mirror_hosts) {
        return json_err("400 Bad Request", "finalUrl host not allowlisted", cors);
    }
    if !req.expected.is_empty() && (req.expected.len() != 64 || !req.expected.chars().all(|c| c.is_ascii_hexdigit())) {
        return json_err("400 Bad Request", "invalid expected hash", cors);
    }
    let origin = match resolve_origin_url(url, &req.origin_url) {
        Ok(o) => o,
        Err(why) => return json_err("400 Bad Request", why, cors),
    };
    let dl_dir = if cfg.download_dir.trim().is_empty() {
        ctx.download_dir.to_string_lossy().to_string()
    } else { cfg.download_dir.clone() };
    let opts = format!("{{\"path\":{}}}", serde_json::to_string(&dl_dir).unwrap_or_default());
    // 把期望 SHA-256 透传给 Gopeed 2.0 原生校验（额外一层保险；本服务 Webhook 仍会独立复核）
    let expected_lower = req.expected.trim().to_ascii_lowercase();
    let task_opts = if expected_lower.len() == 64 && expected_lower.chars().all(|c| c.is_ascii_hexdigit()) {
        serde_json::json!({
            "path": dl_dir,
            "extra": { "checksum": { "algorithm": "sha256", "expected": expected_lower } },
        }).to_string()
    } else {
        opts.clone()
    };

    // Gopeed 未运行时按需以 --hidden 拉起；失败则回 502，由扩展恢复浏览器原生下载
    if let Err(reason) = ensure_gopeed_ready(ctx) {
        log(&ctx.log_file, &format!("DISPATCH aborted: {} (gopeed not ready)", reason));
        return json_err("502 Bad Gateway", reason, cors);
    }

    let resolve_body = format!("{{\"req\":{{\"url\":{}}},\"opts\":{}}}",
        serde_json::to_string(url).unwrap_or_default(), opts);
    let Some((st, rv)) = gopeed_api(ctx, "POST", "/api/v1/resolve", resolve_body.as_bytes()) else {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed resolve failed", cors);
    };
    if st < 200 || st >= 300 || rv.get("code").and_then(|c| c.as_i64()) != Some(0) {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed resolve error", cors);
    }
    let Some(rid) = rv.get("data").and_then(|d| d.get("id")).and_then(|i| i.as_str()).map(|s| s.to_string()) else {
        return json_err("502 Bad Gateway", "gopeed resolve missing rid", cors);
    };
    let name = if req.name.is_empty() {
        rv.get("data").and_then(|d| d.get("res")).and_then(|r| r.get("files"))
            .and_then(|f| f.as_array()).and_then(|a| a.first())
            .and_then(|f| f.get("name")).and_then(|n| n.as_str()).unwrap_or("").to_string()
    } else { req.name.clone() };

    let Some((st, cv)) = gopeed_create_task(ctx, &rid, &task_opts, &opts) else {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed create task failed", cors);
    };
    if st < 200 || st >= 300 || cv.get("code").and_then(|c| c.as_i64()) != Some(0) {
        ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        return json_err("502 Bad Gateway", "gopeed create task error", cors);
    }
    let Some(task_id) = cv.get("data").and_then(|d| d.as_str()).map(|s| s.to_string()) else {
        return json_err("502 Bad Gateway", "gopeed create task missing id", cors);
    };
    ctx.gopeed_api_ok.store(true, Ordering::Relaxed);

    {
        // 只有登记意图时短暂加锁，Gopeed 的 resolve / tasks 网络调用全程在锁外
        let mut store = ctx.lock_intents();
        let mirrors: Vec<String> = req.mirrors.iter()
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| {
                let h = host_of(b);
                !h.is_empty() && ctx.mirror_hosts.iter().any(|m| m == &h)
            })
            .take(6)
            .collect();
        store.put(Intent {
            task_id: task_id.clone(), name, url: url.to_string(),
            expected: expected_lower.clone(), source: req.source,
            repo: req.repo, tag: req.tag, asset_id: req.asset_id, size: req.size,
            ts: if req.ts > 0 { req.ts } else { crate::now_ms() },
            kind: "github".into(),
            origin_url: origin, mirrors, attempt: 0,
        });
        store.save(&ctx.intent_file);
    }
    log(&ctx.log_file, &format!("DISPATCH ok task_id={}", task_id));
    json_ok(&serde_json::json!({"taskId": task_id}), cors)
}

/// 当前配置 + 运行态，供扩展设置页与 exe 配置窗口（GET /config）读取。
/// 令牌只回「是否已配置」，绝不回传明文或 DPAPI 密文。
fn config_view(ctx: &Context, cfg: &Config, saved: bool) -> serde_json::Value {
    let resolved = crate::gopeed::resolve_gopeed_exe(&cfg.gopeed_path);
    let detected = crate::gopeed::resolve_gopeed_exe("");
    let effective_dir = if cfg.download_dir.trim().is_empty() {
        ctx.download_dir.clone()
    } else {
        PathBuf::from(cfg.download_dir.trim())
    };
    serde_json::json!({
        "ok": true,
        "saved": saved,
        "configFile": ctx.config_file.to_string_lossy(),
        "gopeedPath": cfg.gopeed_path,
        "gopeedResolved": resolved.map(|p| p.to_string_lossy().to_string()),
        "gopeedDetected": detected.map(|p| p.to_string_lossy().to_string()),
        "gopeedAutoLaunch": cfg.gopeed_auto_launch,
        "gopeedAutoExit": cfg.gopeed_auto_exit,
        "startupToast": cfg.startup_toast,
        "downloadDir": cfg.download_dir,
        "effectiveDownloadDir": effective_dir.to_string_lossy(),
        "gopeedApiUrl": cfg.gopeed_api_url,
        "apiTokenConfigured": cfg.token_configured(),
        "browserPrefs": cfg.browser_prefs,
        "ready": cfg.direct_mode && cfg.token_configured() && cfg.secret_configured(),
        "directMode": cfg.direct_mode,
        "gopeedApiOk": ctx.gopeed_api_ok.load(Ordering::Relaxed),
    })
}

/// POST /config 的白名单补丁字段（camelCase 与 snake_case 都接受）。
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ConfigPatch {
    #[serde(default, alias = "gopeedPath")]
    pub gopeed_path: Option<String>,
    #[serde(default, alias = "gopeedAutoLaunch")]
    pub gopeed_auto_launch: Option<bool>,
    #[serde(default, alias = "gopeedAutoExit")]
    pub gopeed_auto_exit: Option<bool>,
    #[serde(default, alias = "startupToast")]
    pub startup_toast: Option<bool>,
    #[serde(default, alias = "downloadDir")]
    pub download_dir: Option<String>,
    #[serde(default, alias = "gopeedApiUrl")]
    pub gopeed_api_url: Option<String>,
    #[serde(default, alias = "apiToken")]
    pub api_token: Option<String>,
    /// 浏览器实例 key -> 是否自动安装/更新扩展（缺省 true）
    #[serde(default, alias = "browserInstall")]
    pub browser_install: Option<std::collections::BTreeMap<String, bool>>,
    /// 关闭“已安装扩展，请手动移除”提醒的浏览器实例 key 列表
    #[serde(default, alias = "browserDismiss")]
    pub browser_dismiss: Option<Vec<String>>,
}

/// 校验并应用补丁；任一字段非法则整体不生效（返回给客户端 400）。
/// 令牌只允许写入：非空才更新，明文先转 DPAPI 密文；空串表示保持不变。
pub fn apply_config_patch(cfg: &mut Config, patch: &ConfigPatch) -> Result<(), String> {
    if let Some(raw) = &patch.gopeed_path {
        let p = raw.trim().trim_matches('"').trim().to_string();
        if !p.is_empty() && !PathBuf::from(&p).is_file() {
            return Err("gopeed-path-not-found".into());
        }
        cfg.gopeed_path = p;
    }
    if let Some(v) = patch.gopeed_auto_launch {
        cfg.gopeed_auto_launch = v;
    }
    if let Some(v) = patch.gopeed_auto_exit {
        cfg.gopeed_auto_exit = v;
    }
    if let Some(v) = patch.startup_toast {
        cfg.startup_toast = v;
    }
    if let Some(raw) = &patch.download_dir {
        let d = raw.trim().to_string();
        if !d.is_empty() && !PathBuf::from(&d).is_dir() {
            return Err("download-dir-not-found".into());
        }
        cfg.download_dir = d;
    }
    if let Some(raw) = &patch.gopeed_api_url {
        let u = raw.trim().trim_end_matches('/').to_string();
        let u = if u.is_empty() { "http://127.0.0.1:9999".to_string() } else { u };
        let host = host_of(&u);
        let scheme_ok = u.starts_with("http://");
        let host_ok = matches!(host.as_str(), "127.0.0.1" | "localhost");
        if !scheme_ok || !host_ok || u.len() > 200 {
            return Err("invalid-gopeed-api-url".into());
        }
        cfg.gopeed_api_url = u;
    }
    if let Some(raw) = &patch.api_token {
        let t = raw.trim();
        if !t.is_empty() {
            if t.len() < 8 || t.len() > 512 || t.chars().any(|c| c.is_whitespace()) || t.starts_with("dpapi:") {
                return Err("invalid-api-token".into());
            }
            cfg.api_token = match crate::platform::dpapi_protect(t) {
                Some(enc) => format!("dpapi:{}", enc),
                None => t.to_string(),
            };
        }
    }
    if let Some(map) = &patch.browser_install {
        for (key, enabled) in map {
            let k = key.trim();
            if k.is_empty() || k.len() > 200 {
                return Err("invalid-browser-key".into());
            }
            cfg.browser_prefs.set_enabled(k, *enabled);
        }
    }
    if let Some(list) = &patch.browser_dismiss {
        for key in list {
            let k = key.trim();
            if k.is_empty() || k.len() > 200 {
                return Err("invalid-browser-key".into());
            }
            cfg.browser_prefs.dismiss(k);
        }
    }
    Ok(())
}

fn handle_config_get(ctx: &Context, cors: &str) -> Vec<u8> {
    let cfg = ctx.cfg();
    json_ok(&config_view(ctx, &cfg, false), cors)
}

/// `GET /browsers`：检测本机浏览器实例与扩展状态（只读，不写策略），供 exe 配置窗口展示与勾选
fn handle_browsers(ctx: &Context, cors: &str) -> Vec<u8> {
    let cfg = ctx.cfg();
    let rep = crate::browser_ext::inspect_browsers(&cfg);
    json_ok(&serde_json::json!({
        "ok": true,
        "wantedVersion": rep.wanted_version,
        "updatedAt": rep.updated_at,
        "instances": rep.instances,
    }), cors)
}

fn handle_config_post(ctx: &Context, raw: &str, cors: &str) -> Vec<u8> {
    let patch: ConfigPatch = match serde_json::from_str(raw) {
        Ok(p) => p,
        Err(_) => return json_err("400 Bad Request", "invalid config payload", cors),
    };
    let mut cfg = ctx.cfg();
    if let Err(reason) = apply_config_patch(&mut cfg, &patch) {
        return json_err("400 Bad Request", &reason, cors);
    }
    if let Err(e) = cfg.save(&ctx.config_file) {
        log(&ctx.log_file, &format!("CONFIG save failed: {}", e));
        return json_err("500 Internal Server Error", "save config failed", cors);
    }
    *ctx.config.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
    crate::gopeed_setup::mark_dirty();
    log(&ctx.log_file, &format!(
        "CONFIG updated gopeed_path={} gopeed_auto_launch={} gopeed_auto_exit={} startup_toast={} download_dir={} gopeed_api_url={} api_token_set={}",
        if cfg.gopeed_path.is_empty() { "<auto>" } else { cfg.gopeed_path.as_str() },
        cfg.gopeed_auto_launch,
        cfg.gopeed_auto_exit,
        cfg.startup_toast,
        if cfg.download_dir.is_empty() { "<default>" } else { cfg.download_dir.as_str() },
        cfg.gopeed_api_url,
        patch.api_token.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false),
    ));
    if patch.browser_install.is_some() || patch.browser_dismiss.is_some() {
        log(
            &ctx.log_file,
            &format!(
                "CONFIG browser prefs updated disabled={} dismissed={}",
                cfg.browser_prefs.install.len(),
                cfg.browser_prefs.reminder_dismissed.len()
            ),
        );
    }
    json_ok(&config_view(ctx, &cfg, true), cors)
}

fn handle_status(ctx: &Context, cors: &str) -> Vec<u8> {
    let cfg = ctx.cfg();
    let hint = crate::update::status_hint();
    let (latest, update_available) = match hint {
        Some((latest, has)) => (Some(latest), has),
        None => (None, false),
    };
    json_ok(&serde_json::json!({
        "name": "Mirror Fastlane",
        "version": crate::browser_ext::wanted_version(),
        "ready": cfg.direct_mode && cfg.token_configured() && cfg.secret_configured(),
        "directMode": cfg.direct_mode,
        "tokenConfigured": cfg.token_configured(),
        "needsSecret": !cfg.secret_configured(),
        "gopeedApiOk": ctx.gopeed_api_ok.load(Ordering::Relaxed),
        "latestVersion": latest,
        "updateAvailable": update_available,
        "capabilities": ["dispatch-generic", "headers", "browsers", "update", "tasks"],
    }), cors)
}

/// `GET /update`：向 GitHub 查询最新 Release 并返回更新报告（`?force=1` 强制刷新）。
/// 需要 X-MFL-Client 鉴权；无网络/限额时返回 200 + `ok:false`，由界面展示错误与发布页链接。
fn handle_update(ctx: &Context, path: &str, cors: &str) -> Vec<u8> {
    let force = path
        .split('?')
        .nth(1)
        .map(|q| q.split('&').any(|kv| kv == "force=1" || kv == "force=true"))
        .unwrap_or(false);
    let rep = crate::update::check(force, Some(&ctx.log_file));
    json_ok(&rep, cors)
}

/// `POST /pair`：仅允许扩展来源（浏览器自动带 Origin）获取本机服务密钥，
/// 让用户不必手动把 client_secret 从 exe 复制到扩展设置页。公网网页因 Origin
/// 校验被拒；无 Origin 的请求（curl 等本机进程）也不能拿到。
fn handle_pair(ctx: &Context, cors: &str) -> Vec<u8> {
    let cfg = ctx.cfg();
    let secret = cfg.client_secret.trim();
    if secret.is_empty() {
        return json_err("503 Service Unavailable", "secret not configured", cors);
    }
    log(&ctx.log_file, "PAIR client secret delivered to extension origin");
    json_ok(&serde_json::json!({
        "ok": true,
        "secret": secret,
        "host": format!("http://127.0.0.1:{}", if cfg.port == 0 { 19317 } else { cfg.port }),
    }), cors)
}

fn handle_results(ctx: &Context, query: &str, cors: &str) -> Vec<u8> {
    let since = query.split('?').nth(1).unwrap_or("")
        .split('&').find_map(|kv| kv.strip_prefix("since="))
        .and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let list: Vec<ResultEntry> = {
        let store = ctx.lock_intents();
        store.results_since(since).into_iter().cloned().collect()
    };
    json_ok(&list, cors)
}

/// `GET /tasks`：代理 Gopeed 任务列表（裁剪字段）+ 最近校验结果，供弹窗任务中心使用。
fn handle_tasks(ctx: &Context, cors: &str) -> Vec<u8> {
    let mut gopeed_ok = false;
    let mut tasks: Vec<serde_json::Value> = Vec::new();
    // 弹窗每 1.5s 轮询一次：Gopeed 离线时不能卡满 6s，否则任务中心会显得卡死
    if let Some((st, v)) = gopeed_api_timeout(ctx, "GET", "/api/v1/tasks", &[], 1500) {
        if (200..300).contains(&st) && v.get("code").and_then(|c| c.as_i64()) == Some(0) {
            gopeed_ok = true;
            if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
                for t in arr.iter().take(50) {
                    let prog = t.get("progress").cloned().unwrap_or(serde_json::json!({}));
                    let total = t.get("meta").and_then(|m| m.get("res")).and_then(|r| r.get("size"))
                        .and_then(|s| s.as_i64())
                        .or_else(|| t.get("size").and_then(|s| s.as_i64()))
                        .unwrap_or(0);
                    tasks.push(serde_json::json!({
                        "id": t.get("id").and_then(|x| x.as_str()).unwrap_or(""),
                        "name": t.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                        "status": t.get("status").and_then(|x| x.as_str()).unwrap_or(""),
                        "progress": {
                            "downloaded": prog.get("downloaded").and_then(|x| x.as_f64()).unwrap_or(0.0) as i64,
                            "total": total,
                            "speed": prog.get("speed").and_then(|x| x.as_f64()).unwrap_or(0.0) as i64,
                        },
                    }));
                }
            }
        } else {
            ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
        }
    }
    let results: Vec<ResultEntry> = {
        let store = ctx.lock_intents();
        store.results.iter().take(20).cloned().collect()
    };
    json_ok(&serde_json::json!({
        "ok": true,
        "gopeedOk": gopeed_ok,
        "tasks": tasks,
        "results": results,
    }), cors)
}

/// `POST /tasks/action`：暂停 / 继续 / 取消（删除）Gopeed 任务。
fn handle_task_action(ctx: &Context, raw: &str, cors: &str) -> Vec<u8> {
    #[derive(Deserialize)]
    struct Act { #[serde(default)] id: String, #[serde(default)] action: String }
    let Ok(a) = serde_json::from_str::<Act>(raw) else {
        return json_err("400 Bad Request", "invalid payload", cors);
    };
    let id = a.id.trim();
    if id.is_empty() || id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c)) {
        return json_err("400 Bad Request", "invalid task id", cors);
    }
    let action = a.action.trim().to_ascii_lowercase();
    let (method, path) = match action.as_str() {
        "pause" => ("PUT", format!("/api/v1/tasks/{}/pause", id)),
        "continue" => ("PUT", format!("/api/v1/tasks/{}/continue", id)),
        "cancel" => ("DELETE", format!("/api/v1/tasks/{}?force=false", id)),
        _ => return json_err("400 Bad Request", "unknown action", cors),
    };
    match gopeed_api(ctx, method, &path, &[]) {
        Some((st, v)) if (200..300).contains(&st) && v.get("code").and_then(|c| c.as_i64()) == Some(0) => {
            json_ok(&serde_json::json!({"ok": true}), cors)
        }
        _ => {
            ctx.gopeed_api_ok.store(false, Ordering::Relaxed);
            json_err("502 Bad Gateway", "gopeed action failed", cors)
        }
    }
}

fn is_ready_file(p: &std::path::Path) -> bool {
    p.is_file() && std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false)
}

/// Gopeed 遇到同名文件时可能把落盘名改成 `foo (1).zip`；按同目录 + 同主名 + 新写入时间找回
fn is_renamed_variant(name: &str, stem: &str, ext: &str) -> bool {
    if !name.ends_with(ext) { return false; }
    let mid = &name[..name.len() - ext.len()];
    let Some(rest) = mid.strip_prefix(stem) else { return false; };
    let rest = rest.trim();
    if rest.is_empty() { return false; }
    let digits = if let Some(s) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        s.trim()
    } else if let Some(s) = rest.strip_prefix('_').or_else(|| rest.strip_prefix('-')) {
        s.trim()
    } else { return false; };
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn find_renamed_file(exact: &std::path::Path, intent_ts: i64) -> Option<PathBuf> {
    let dir = exact.parent()?;
    let target = exact.file_name()?.to_string_lossy().to_string();
    let dot = target.rfind('.')?;
    if dot == 0 { return None; }
    let (stem, ext) = target.split_at(dot);
    let min_mtime = if intent_ts > 0 { intent_ts - 120_000 } else { 0 };
    let mut best: Option<(i64, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_renamed_variant(&name, stem, ext) { continue; }
        let path = entry.path();
        if !is_ready_file(&path) { continue; }
        let mt = crate::file_mtime_ms(&path);
        if min_mtime > 0 && mt + 2000 < min_mtime { continue; }
        if best.as_ref().map(|(t, _)| mt > *t).unwrap_or(true) {
            best = Some((mt, path));
        }
    }
    best.map(|(_, p)| p)
}

fn resolve_download_file(
    task: &WebhookTask, intent: &Intent, tries: u32,
) -> Option<PathBuf> {
    let exact = task_file_path(task)?;
    for _ in 0..tries {
        if is_ready_file(&exact) { return Some(exact); }
        thread::sleep(Duration::from_millis(200));
    }
    if is_ready_file(&exact) { return Some(exact); }
    find_renamed_file(&exact, intent.ts)
}

const MAX_MIRROR_RETRIES: i32 = 2;

fn mirror_base_of(url: &str) -> String {
    if let Some(idx) = url.find("/http://").or_else(|| url.find("/https://")) {
        return url[..idx].trim_end_matches('/').to_string();
    }
    String::new()
}

/// 镜像任务失败后自动换下一个候选镜像重建 Gopeed 任务（最多 MAX_MIRROR_RETRIES 次）。
/// 新任务登记新 intent（task.id 变了），后续 Webhook 照常校验；旧 intent 被移除。
fn retry_with_next_mirror(ctx: &Context, intent: &Intent, current_host: &str) -> bool {
    if intent.kind != "github" || intent.attempt >= MAX_MIRROR_RETRIES { return false; }
    let origin = intent.origin_url.trim().to_string();
    if !is_github_origin_url(&origin) { return false; }
    let current_base = mirror_base_of(&intent.url);
    let current_base_host = host_of(&current_base);
    let mut next_url = None;
    for b in &intent.mirrors {
        let base = b.trim().trim_end_matches('/');
        if base.is_empty() { continue; }
        let h = host_of(base);
        if h.is_empty() || h == current_host || h == current_base_host { continue; }
        let candidate = format!("{}/{}", base, origin);
        if !allowed_final_url(&candidate, &ctx.mirror_hosts) { continue; }
        next_url = Some(candidate);
        break;
    }
    let Some(next_url) = next_url else { return false; };
    if ensure_gopeed_ready(ctx).is_err() { return false; }
    let cfg = ctx.cfg();
    let dl_dir = if cfg.download_dir.trim().is_empty() {
        ctx.download_dir.to_string_lossy().to_string()
    } else { cfg.download_dir.clone() };
    let opts = format!("{{\"path\":{}}}", serde_json::to_string(&dl_dir).unwrap_or_default());
    let resolve_body = format!("{{\"req\":{{\"url\":{}}},\"opts\":{}}}",
        serde_json::to_string(&next_url).unwrap_or_default(), opts);
    let Some((st, rv)) = gopeed_api(ctx, "POST", "/api/v1/resolve", resolve_body.as_bytes()) else { return false; };
    if !(200..300).contains(&st) || rv.get("code").and_then(|c| c.as_i64()) != Some(0) { return false; }
    let Some(rid) = rv.get("data").and_then(|d| d.get("id")).and_then(|i| i.as_str()).map(|s| s.to_string()) else { return false; };
    let expected_lower = intent.expected.trim().to_ascii_lowercase();
    let task_opts = if expected_lower.len() == 64 && expected_lower.chars().all(|c| c.is_ascii_hexdigit()) {
        serde_json::json!({
            "path": dl_dir,
            "extra": { "checksum": { "algorithm": "sha256", "expected": expected_lower } },
        }).to_string()
    } else { opts.clone() };
    let Some((st2, cv)) = gopeed_create_task(ctx, &rid, &task_opts, &opts) else { return false; };
    if !(200..300).contains(&st2) || cv.get("code").and_then(|c| c.as_i64()) != Some(0) { return false; }
    let Some(new_id) = cv.get("data").and_then(|d| d.as_str()).map(|s| s.to_string()) else { return false; };
    let mut next = intent.clone();
    next.task_id = new_id.clone();
    next.url = next_url;
    next.attempt = intent.attempt + 1;
    next.ts = crate::now_ms();
    {
        let mut store = ctx.lock_intents();
        store.take(&intent.task_id);
        store.put(next);
        store.save(&ctx.intent_file);
    }
    log(&ctx.log_file, &format!(
        "RETRY mirror switch task={} -> {} attempt={}", intent.task_id, new_id, intent.attempt + 1));
    true
}

fn push_unverified_result(ctx: &Context, task_id: &str, name: &str, intent: &Intent, reason: &str) {
    // 同一任务反复失败只保留一条“未能校验”，不刷屏
    let mut store = ctx.lock_intents();
    let dup = !task_id.is_empty()
        && store.results.iter().any(|r| r.task_id == task_id && r.trust == "error");
    if !dup {
        store.push_result(ResultEntry {
            task_id: task_id.to_string(),
            name: name.to_string(),
            actual: String::new(),
            state: "fail".into(),
            trust: "error".into(),
            ts: crate::now_ms(),
            host: host_of(&intent.url),
            expected: intent.expected.clone(),
            size: intent.size,
            reason: reason.to_string(),
            retry: intent.attempt,
        });
    }
    store.save(&ctx.intent_file);
}

fn done_seen(ctx: &Context, task_id: &str) -> bool {
    !task_id.is_empty() && ctx.lock_state().done_ids.iter().any(|x| x == task_id)
}

pub fn handle_event(ctx: &Context, raw: &str) -> String {
    handle_event_inner(ctx, raw, 15)
}

fn handle_event_inner(ctx: &Context, raw: &str, wait_tries: u32) -> String {
    let Ok(ev) = serde_json::from_str::<WebhookEvent>(raw) else {
        return "bad-payload".into();
    };
    if !matches!(ev.event.as_str(), "DOWNLOAD_DONE" | "DOWNLOAD_ERROR" | "DOWNLOAD_PAUSE") {
        return "unknown-event".into();
    }
    if ev.event == "DOWNLOAD_PAUSE" { return "pause".into(); }
    let Some(task) = ev.payload.task.clone() else { return "no-task".into() };
    let raw_url = task.meta.req.raw_url.clone();
    let url = if task.meta.req.url.is_empty() { raw_url.clone() } else { task.meta.req.url.clone() };
    let host = host_of(&url);
    let task_id = task.id.clone();
    let ts = if ev.time > 0 { ev.time } else { crate::now_ms() };
    let name = if !task.meta.opts.name.is_empty() { task.meta.opts.name.clone() }
        else { task.name.clone() };

    // 只读取意图，不提前删除：校验失败或下载失败时要留着，等 Gopeed 重试或补发事件继续校验
    let Some(intent) = (if task_id.is_empty() { None } else { ctx.peek_intent(&task_id) }) else {
        if ev.event == "DOWNLOAD_DONE" && done_seen(ctx, &task_id) {
            return "duplicate".into();
        }
        return "no-intent".into();
    };

    if ev.event == "DOWNLOAD_ERROR" {
        if !task_id.is_empty() && ctx.lock_state().error_ids.iter().any(|x| x == &task_id) {
            return "duplicate".into();
        }
        let file_path = task_file_path(&task);
        let path_str = file_path.as_ref().map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "<下载失败>".into());
        write_outbox_line(&ctx.outbox, &path_str, "", "fail", "");
        ctx.emit("下载失败", "本次下载未完成，未做哈希校验");
        {
            let mut st = ctx.lock_state();
            st.updated_at = ts;
            State::push_id(&mut st.error_ids, &task_id);
            if ctx.mirror_hosts.iter().any(|m| m == &host) {
                let m = st.mirrors.entry(host.clone()).or_insert_with(MirrorStat::default);
                m.failures += 1;
                m.last_at = ts;
                m.last_name = name.clone();
                m.last_url = url.clone();
            }
            st.push_recent(RecentEvent { ts, event: ev.event.clone(), name: name.clone(), host: host.clone(), url });
            st.save(&ctx.state_file);
        }
        // 镜像任务失败：先尝试自动换下一个候选镜像重建任务；能换源就不把这次失败写成最终结论
        if retry_with_next_mirror(ctx, &intent, &host) {
            log(&ctx.log_file, &format!("DOWNLOAD_ERROR retried on next mirror task={} host={}", task_id, host));
            return "retried".into();
        }
        // 推一条“下载失败”结果给扩展，但保留意图：重试成功后同一 task.id 仍可校验
        {
            let mut store = ctx.lock_intents();
            store.push_result(ResultEntry {
                task_id: task_id.clone(), name: name.clone(), actual: String::new(),
                state: "fail".into(), trust: String::new(), ts,
                host: host.clone(), expected: intent.expected.clone(), size: intent.size,
                reason: "下载失败".into(), retry: intent.attempt,
            });
            store.save(&ctx.intent_file);
        }
        log(&ctx.log_file, &format!("DOWNLOAD_ERROR written task={} host={} outbox={}", task_id, host, path_str));
        return "written".into();
    }

    // DOWNLOAD_DONE
    let already_done = done_seen(ctx, &task_id);
    if !already_done {
        let mut st = ctx.lock_state();
        st.updated_at = ts;
        if ctx.mirror_hosts.iter().any(|m| m == &host) {
            let m = st.mirrors.entry(host.clone()).or_insert_with(MirrorStat::default);
            m.failures = 0;
            m.last_success_at = ts;
        }
        State::push_id(&mut st.done_ids, &task_id);
        st.push_recent(RecentEvent { ts, event: ev.event.clone(), name: name.clone(), host: host.clone(), url });
        st.save(&ctx.state_file);
    } else {
        log(&ctx.log_file, &format!("DOWNLOAD_DONE retry verify task={}", task_id));
    }

    // 通用下载（非 GitHub）：不等文件落盘、不定位文件、不做 SHA-256，直接回流完成结果。
    // 落盘文件名/目录可能与配置不同，若走文件查找失败会被误报成“未能完成校验”。
    if intent.kind == "generic" {
        let mut store = ctx.lock_intents();
        store.take(&task_id);
        store.push_result(ResultEntry {
            task_id: task_id.clone(), name: name.clone(), actual: String::new(),
            state: "ok".into(), trust: "skipped".into(), ts: crate::now_ms(),
            host: host.clone(), expected: String::new(), size: intent.size,
            reason: "通用下载不做校验".into(), retry: intent.attempt,
        });
        store.save(&ctx.intent_file);
        log(&ctx.log_file, &format!("DONE generic (skip file lookup/hash) task={} name={}", task_id, name));
        return "done-generic".into();
    }

    let Some(file_path) = resolve_download_file(&task, &intent, wait_tries) else {
        push_unverified_result(ctx, &task_id, &name, &intent, "未找到落盘文件");
        ctx.emit("未能完成校验", "下载已完成，但未找到落盘文件；可在 Gopeed 重试或手动比对");
        log(&ctx.log_file, &format!("DONE skipped (file not ready) task={} name={}", task_id, name));
        return "done-no-file".into();
    };
    let exact = task_file_path(&task);
    if exact.as_deref() != Some(file_path.as_path()) {
        log(&ctx.log_file, &format!("DONE resolved renamed file {}", file_path.display()));
    }

    // SHA-256、回源 GitHub API 与通知都在锁外执行，多个下载同时完成互不阻塞
    let outcome = crate::verify::verify_with_intent(&file_path, &intent.name, &intent, &ctx.outbox,
        ctx.token_file.as_deref(), &ctx.default_token_file, &ctx.log_file, ctx.no_net, ctx.no_notify);
    match outcome {
        Some(o) => {
            let state = if matches!(o.trust.verdict.as_str(), "fail" | "conflict") {
                o.trust.verdict.clone()
            } else { "ok".into() };
            let actual_size = std::fs::metadata(&file_path).map(|m| m.len() as i64).unwrap_or(0);
            let reason = if intent.size > 0 && actual_size != intent.size {
                format!("大小异常：本地 {} / 官方 {}", actual_size, intent.size)
            } else {
                o.trust.label.clone()
            };
            {
                let mut store = ctx.lock_intents();
                store.take(&task_id);
                store.push_result(ResultEntry {
                    task_id: task_id.clone(), name: name.clone(),
                    actual: o.actual, state, trust: o.trust.verdict.clone(), ts: crate::now_ms(),
                    host: host.clone(), expected: intent.expected.clone(), size: intent.size,
                    reason, retry: intent.attempt,
                });
                store.save(&ctx.intent_file);
            }
            log(&ctx.log_file, &format!("DONE hook {} ({}) source=intent", file_path.display(), o.trust.verdict));
            "done".into()
        }
        None => {
            // 校验没跑成也必须回流一条结果，否则扩展一直停在“等待本次校验…”
            push_unverified_result(ctx, &task_id, &name, &intent, "文件读取失败");
            ctx.emit("未能完成校验", "下载已完成，但文件读取失败；请稍后重试或手动比对");
            log(&ctx.log_file, &format!("DONE hook failed (hash unreadable) {}", file_path.display()));
            "done-verify-failed".into()
        }
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String, String, String)> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 { return None; }
        data.extend_from_slice(&buf[..n]);
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if data.len() > 64 * 1024 { return None; }
    }
    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
    let mut line = head.lines();
    let request_line = line.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let content_len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
        })
        .unwrap_or(0);
    if content_len > 1024 * 1024 { return None; }
    while data.len() < header_end + content_len {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 { break; }
        data.extend_from_slice(&buf[..n]);
    }
    let end = (header_end + content_len).min(data.len());
    let body = String::from_utf8_lossy(&data[header_end..end]).to_string();
    Some((method, path, body, head))
}

fn handle_conn(mut stream: std::net::TcpStream, ctx: Arc<Context>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some((method, path, body, head)) = read_http_request(&mut stream) else { return };
    let origin = header_of(&head, "origin");
    let client = header_of(&head, CLIENT_HEADER).unwrap_or_default();

    // 公网网页的 Origin 一律拒绝；只有扩展 Origin 或无 Origin 的本机请求继续
    if let Some(o) = &origin {
        if !is_extension_origin(o) {
            let _ = stream.write_all(&response("403 Forbidden", "origin denied", "", ""));
            return;
        }
    }
    let cors = cors_for_origin(origin.as_deref());
    let ext_endpoint = path.starts_with("/status")
        || path.starts_with("/result")
        || path.starts_with("/dispatch")
        || path.starts_with("/tasks")
        || path.starts_with("/update")
        || path.starts_with("/browsers")
        || path.starts_with("/config");
    let secret_ok = secret_matches(ctx.cfg().client_secret.trim(), &client);
    let pair_origin_ok = matches!(&origin, Some(o) if is_extension_origin(o));

    let mut after_write: Option<(u64, &'static str)> = None;
    let resp = if method == "OPTIONS" {
        if origin.is_some() { response("204 No Content", "", &cors, "") }
        else { response("403 Forbidden", "origin required", "", "") }
    } else if method == "POST" && path.starts_with("/pair") {
        if pair_origin_ok {
            handle_pair(&ctx, &cors)
        } else {
            json_err("403 Forbidden", "extension origin required", "")
        }
    } else if ext_endpoint && !secret_ok {
        json_err("401 Unauthorized", "invalid client secret", &cors)
    } else if method == "GET" && path.starts_with("/status") {
        handle_status(&ctx, &cors)
    } else if method == "GET" && path.starts_with("/update") {
        handle_update(&ctx, &path, &cors)
    } else if method == "GET" && path.starts_with("/result") {
        handle_results(&ctx, &path, &cors)
    } else if method == "GET" && path.starts_with("/tasks") {
        handle_tasks(&ctx, &cors)
    } else if method == "POST" && path.starts_with("/tasks/action") {
        handle_task_action(&ctx, &body, &cors)
    } else if method == "GET" && path.starts_with("/config") {
        handle_config_get(&ctx, &cors)
    } else if method == "GET" && path.starts_with("/browsers") {
        handle_browsers(&ctx, &cors)
    } else if method == "POST" && path.starts_with("/config") {
        handle_config_post(&ctx, &body, &cors)
    } else if method == "POST" && path.starts_with("/dispatch") {
        let r = handle_dispatch(&ctx, &body, &cors);
        if !r.starts_with(b"HTTP/1.1 200") {
            // 调度失败（如刚拉起 Gopeed 却创建任务失败）也要检查是否应回收空闲进程
            after_write = Some((1800, "dispatch-failed"));
        }
        r
    } else if method == "POST" {
        let reason = handle_event(&ctx, &body);
        let _ = reason;
        // 先回 200，再延迟检查是否所有任务都已结束，避免在 webhook 请求未返回时结束 Gopeed
        after_write = Some((1500, "webhook"));
        response("200 OK", "ok", &cors, "")
    } else {
        response("405 Method Not Allowed", "POST only", &cors, "")
    };
    let _ = stream.write_all(&resp);
    if let Some((delay, reason)) = after_write {
        spawn_idle_exit_check(&ctx, delay, reason);
    }
}

pub fn serve(ctx: Context, port: u16) -> std::io::Result<()> {
    // 升级/重启计划任务时旧进程释放 19317 端口可能慢半拍；短暂重试避免误退出
    let mut listener = None;
    let mut last_err = None;
    for attempt in 0..25 {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => { listener = Some(l); break; }
            Err(e) => {
                last_err = Some(e);
                if attempt < 24 { thread::sleep(Duration::from_millis(300)); }
            }
        }
    }
    let Some(listener) = listener else {
        let e = last_err.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::AddrInUse, "bind failed"));
        log(&ctx.log_file, &format!("serve failed: cannot bind 127.0.0.1:{}: {}", port, e));
        return Err(e);
    };
    let cfg0 = ctx.cfg();
    let exe_hint = crate::gopeed::resolve_gopeed_exe(&cfg0.gopeed_path)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "<not found>".into());
    log(&ctx.log_file, &format!(
        "listening http://127.0.0.1:{} outbox={} mirrors={} (log rotates at {} B, {} backups) gopeed_auto_launch={} gopeed_auto_exit={} gopeed_exe={} startup_toast={}",
        port, ctx.outbox.display(), ctx.mirror_hosts.len(), crate::LOG_MAX_BYTES, crate::LOG_BACKUPS,
        cfg0.gopeed_auto_launch, cfg0.gopeed_auto_exit, exe_hint, cfg0.startup_toast));
    let ctx = Arc::new(ctx);
    // 后台同步 Gopeed 配置：服务启动时先对齐一次；之后当 config 变更（mark_dirty）或
    // Gopeed 退出后仍未同步时重试。Gopeed 运行中绝不改写数据库，避免打断任务/损坏文件。
    {
        let sctx = ctx.clone();
        thread::spawn(move || {
            let mut done_gen = 0u64;
            let mut last_note = String::new();
            loop {
                let gen = crate::gopeed_setup::dirty_generation();
                if gen != done_gen && !crate::gopeed::any_gopeed_process() {
                    let cfg = sctx.cfg();
                    let rep = crate::gopeed_setup::ensure_configured(&cfg, &sctx.log_file);
                    if rep.ok() {
                        done_gen = gen;
                        if rep.status == "configured" {
                            log(&sctx.log_file, &format!(
                                "GOPEED 后台自动配置完成 db={} fields={}",
                                rep.db_path.as_deref().unwrap_or("<none>"),
                                rep.changed.join(",")
                            ));
                        }
                        last_note.clear();
                    } else if last_note != rep.status {
                        log(&sctx.log_file, &format!("GOPEED 后台同步暂未完成 status={} msg={}", rep.status, rep.message));
                        last_note = rep.status.clone();
                    }
                }
                thread::sleep(Duration::from_secs(20));
            }
        });
    }
    // 启动后预查一次更新：让设置窗口和扩展弹窗打开时能立刻从 /update 或 /status 拿到缓存结果
    {
        let uctx = ctx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(3));
            let _ = crate::update::check(true, Some(&uctx.log_file));
        });
    }
    // 空闲巡检兜底：webhook 丢失、调度失败或用户手动另建任务后完成，都能在无人调度时回收托管的 Gopeed
    {
        let wctx = ctx.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(20));
            maybe_exit_idle_gopeed(&wctx, "watchdog");
        });
    }
    let inflight = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if inflight.fetch_add(1, Ordering::Relaxed) >= MAX_CONCURRENT {
            inflight.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let ctx = ctx.clone();
        let inflight = inflight.clone();
        thread::spawn(move || {
            handle_conn(stream, ctx);
            inflight.fetch_sub(1, Ordering::Relaxed);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_variants() {
        assert_eq!(host_of("https://GhFast.Top/abc"), "ghfast.top");
        assert_eq!(host_of("https://user:pass@cdn.gh-proxy.org:443/x"), "cdn.gh-proxy.org");
        assert_eq!(host_of("bad"), "");
    }

    #[test]
    fn webhook_parses_camelcase_raw_url() {
        let e: WebhookEvent = serde_json::from_str(
            r#"{"event":"DOWNLOAD_ERROR","time":1,"payload":{"task":{"id":"x","meta":{"req":{"rawUrl":"https://github.com/o/r/a.zip"}}}}}"#).unwrap();
        assert_eq!(e.payload.task.unwrap().meta.req.raw_url, "https://github.com/o/r/a.zip");
    }

    #[test]
    fn task_file_path_from_payload() {
        let t: WebhookTask = serde_json::from_str(
            r#"{"id":"x","meta":{"opts":{"name":"app.zip","path":"E:\\360Downloads"}}}"#).unwrap();
        assert_eq!(task_file_path(&t).unwrap().to_string_lossy(), r"E:\360Downloads\app.zip");
    }

    #[test]
    fn dispatch_parses_both_url_keys() {
        let a: DispatchRequest = serde_json::from_str(r#"{"finalUrl":"https://a/b","expected":"aa"}"#).unwrap();
        let b: DispatchRequest = serde_json::from_str(r#"{"final_url":"https://a/b"}"#).unwrap();
        assert_eq!(a.url(), "https://a/b");
        assert_eq!(b.url(), "https://a/b");
    }

    #[test]
    fn gopeed_target_rejects_remote_host() {
        assert_eq!(gopeed_target("http://127.0.0.1:9999"), Some(("127.0.0.1".into(), 9999)));
        assert_eq!(gopeed_target("http://example.com:9999"), None);
    }

    #[test]
    fn secret_matches_is_exact() {
        let s = "a".repeat(32);
        assert!(secret_matches(&s, &s));
        assert!(!secret_matches(&s, &"b".repeat(32)));
        assert!(!secret_matches(&s, "short"));
        assert!(!secret_matches("", ""));
    }

    #[test]
    fn origin_allowlist_only_extensions() {
        assert!(is_extension_origin("chrome-extension://abcdefg"));
        assert!(is_extension_origin("moz-extension://1234-5678"));
        assert!(!is_extension_origin("https://evil.example"));
        assert!(!is_extension_origin("http://127.0.0.1:19317"));
        let c = cors_for_origin(Some("https://evil.example"));
        assert!(c.is_empty());
        let c = cors_for_origin(Some("chrome-extension://abcdefg"));
        assert!(c.contains("Access-Control-Allow-Origin: chrome-extension://abcdefg"));
        assert!(c.contains("X-MFL-Client"));
    }

    #[test]
    fn final_url_allowlist() {
        let mirrors = vec!["ghfast.top".into(), "cdn.gh-proxy.org".into()];
        assert!(allowed_final_url("https://github.com/o/r/releases/download/v1/a.zip", &mirrors));
        assert!(allowed_final_url("https://ghfast.top/https://github.com/o/r/a.zip", &mirrors));
        assert!(!allowed_final_url("https://github.com.evil.com/a.zip", &mirrors));
        assert!(!allowed_final_url("https://evil.example/a.zip", &mirrors));
        assert!(!allowed_final_url("http://127.0.0.1:9/x", &mirrors));
        assert!(!allowed_final_url("ftp://github.com/a.zip", &mirrors));
    }

    fn test_ctx(secret: &str) -> Context {
        let dir = unique_dir();
        let mut cfg = Config::default();
        cfg.client_secret = secret.into();
        cfg.api_token = "test-token-12345".into();
        // 单测默认不拉起/结束真实 Gopeed，避免影响开发机上正在运行的实例
        cfg.gopeed_auto_launch = false;
        cfg.gopeed_auto_exit = false;
        Context {
            download_dir: dir.clone(),
            outbox: dir.join("outbox.txt"),
            state_file: dir.join("state.json"),
            intent_file: dir.join("intents.json"),
            log_file: dir.join("log.txt"),
            token_file: None,
            default_token_file: dir.join("auth.txt"),
            mirror_hosts: vec!["ghfast.top".into()],
            no_net: true,
            no_notify: true,
            config_file: dir.join("config.json"),
            config: RwLock::new(cfg),
            intents: Mutex::new(IntentStore::default()),
            state: Mutex::new(State::default()),
            gopeed_api_ok: AtomicBool::new(false),
            dispatch_active: AtomicUsize::new(0),
        }
    }

    fn unique_dir() -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mfl_http_test_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn call(ctx: Context, raw_req: &str) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctx = Arc::new(ctx);
        let h = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            handle_conn(s, ctx);
        });
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.write_all(raw_req.as_bytes()).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        h.join().unwrap();
        out
    }

    #[test]
    fn http_auth_rejects_web_origin_and_wrong_secret() {
        let s = "s".repeat(32);
        let web = call(test_ctx(&s),
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n");
        assert!(web.starts_with("HTTP/1.1 403"), "{}", web);
        assert!(!web.contains("Access-Control-Allow-Origin"));

        let bad = call(test_ctx(&s),
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: wrong\r\n\r\n");
        assert!(bad.starts_with("HTTP/1.1 401"), "{}", bad);

        let good = call(test_ctx(&s), &format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\n\r\n", s));
        assert!(good.starts_with("HTTP/1.1 200"), "{}", good);
        assert!(good.contains("Access-Control-Allow-Origin: chrome-extension://abc"));
        assert!(good.contains("\"ready\":true"));
        assert!(!good.contains("outbox"));

        // 更新检查接口同样需要密钥；错误密钥直接 401，不会去打 GitHub
        let upd_bad = call(test_ctx(&s),
            "GET /update?force=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: wrong\r\n\r\n");
        assert!(upd_bad.starts_with("HTTP/1.1 401"), "{}", upd_bad);
        let upd_web = call(test_ctx(&s),
            "GET /update HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n");
        assert!(upd_web.starts_with("HTTP/1.1 403"), "{}", upd_web);
    }

    #[test]
    fn http_status_reports_embedded_version_and_update_fields() {
        let s = "s".repeat(32);
        let r = call(test_ctx(&s), &format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\n\r\n", s));
        assert!(r.starts_with("HTTP/1.1 200"), "{}", r);
        assert!(r.contains(&format!("\"version\":\"{}\"", crate::browser_ext::wanted_version())), "{}", r);
        assert!(r.contains("\"latestVersion\":"), "{}", r);
        assert!(r.contains("\"updateAvailable\":"), "{}", r);
    }

    #[test]
    fn http_pair_only_for_extension_origin() {
        let s = "s".repeat(32);
        let ok = call(test_ctx(&s), &format!(
            "POST /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abcdefg\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"));
        assert!(ok.starts_with("HTTP/1.1 200"), "{}", ok);
        assert!(ok.contains(&format!("\"secret\":\"{}\"", s)), "{}", ok);
        assert!(ok.contains("Access-Control-Allow-Origin: chrome-extension://abcdefg"));
        assert!(ok.contains("\"host\":\"http://127.0.0.1:19317\""), "{}", ok);

        let no_origin = call(test_ctx(&s),
            "POST /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}");
        assert!(no_origin.starts_with("HTTP/1.1 403"), "{}", no_origin);
        assert!(!no_origin.contains(&s));

        let web = call(test_ctx(&s), &format!(
            "POST /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"));
        assert!(web.starts_with("HTTP/1.1 403"), "{}", web);
        assert!(!web.contains(&s));

        // 预检不要求密钥
        let opt = call(test_ctx(&s), &format!(
            "OPTIONS /pair HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abcdefg\r\nAccess-Control-Request-Method: POST\r\n\r\n"));
        assert!(opt.starts_with("HTTP/1.1 204"), "{}", opt);
        assert!(opt.contains("Access-Control-Allow-Headers: Content-Type, X-MFL-Client"));
    }

    #[test]
    fn http_dispatch_rejects_non_allowlisted_host_before_gopeed() {
        let s = "s".repeat(32);
        let body = r#"{"finalUrl":"https://evil.example/a.zip","expected":""}"#;
        let req = format!(
            "POST /dispatch HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, body.len(), body);
        let r = call(test_ctx(&s), &req);
        assert!(r.starts_with("HTTP/1.1 400"), "{}", r);
        assert!(r.contains("not allowlisted"));
    }

    #[test]
    fn generic_url_validation_blocks_private_and_non_https() {
        assert!(validate_generic_url("https://example.com/a.zip").is_ok());
        assert!(validate_generic_url("https://example.com:8443/a/b?x=1").is_ok());
        assert!(validate_generic_url("https://8.8.8.8/a.bin").is_ok());
        for bad in [
            "http://example.com/a.zip",
            "https://user:pass@example.com/a.zip",
            "https://localhost/a.zip",
            "https://foo.localhost/a.zip",
            "https://printer.local/a.zip",
            "https://127.0.0.1/a.zip",
            "https://10.1.2.3/a.zip",
            "https://172.20.1.1/a.zip",
            "https://192.168.1.2/a.zip",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/a.zip",
            "https://0.0.0.0/a.zip",
            "https://[::1]/a.zip",
            "https://[fe80::1]/a.zip",
            "https://[fc00::1]/a.zip",
            "https://intranet/a.zip",
            "https://example.com/a b.zip",
            "https://localhost./a.zip",
            "https://printer.local./a.zip",
            "https://127.0.0.1./a.zip",
            "https://127.1/a.zip",
            "https://0177.0.0.1/a.zip",
            "https://0x7f.0.0.1/a.zip",
            "https://127..0.1/a.zip",
            "",
        ] {
            assert!(validate_generic_url(bad).is_err(), "should reject {}", bad);
        }
    }

    #[test]
    fn generic_headers_whitelist_and_limits() {
        let mut raw = BTreeMap::new();
        raw.insert("cookie".to_string(), "a=b".to_string());
        raw.insert("Referer".to_string(), "https://example.com/".to_string());
        raw.insert("User-Agent".to_string(), "MFL/1".to_string());
        let ok = sanitize_generic_headers(&raw).unwrap();
        assert_eq!(ok.get("Cookie").map(String::as_str), Some("a=b"));
        assert_eq!(ok.get("Referer").map(String::as_str), Some("https://example.com/"));
        assert_eq!(ok.get("User-Agent").map(String::as_str), Some("MFL/1"));

        let mut bad = BTreeMap::new();
        bad.insert("X-Evil".to_string(), "1".to_string());
        assert_eq!(sanitize_generic_headers(&bad).unwrap_err(), "header not allowed");

        let mut crlf = BTreeMap::new();
        crlf.insert("Cookie".to_string(), "a=b\r\nX-Injected: 1".to_string());
        assert_eq!(sanitize_generic_headers(&crlf).unwrap_err(), "invalid header value");

        let mut many = BTreeMap::new();
        for i in 0..20 { many.insert(format!("authorization{}", i), "x".to_string()); }
        assert!(sanitize_generic_headers(&many).is_err());

        let mut huge = BTreeMap::new();
        huge.insert("Cookie".to_string(), "a".repeat(5000));
        assert_eq!(sanitize_generic_headers(&huge).unwrap_err(), "invalid header value");

        let mut origin = BTreeMap::new();
        origin.insert("Origin".to_string(), "https://example.com".to_string());
        assert_eq!(sanitize_generic_headers(&origin).unwrap_err(), "header not allowed");
    }

    #[test]
    fn generic_done_skips_file_lookup_even_when_file_missing() {
        let s = "s".repeat(32);
        let ctx = test_ctx(&s);
        ctx.lock_intents().put(Intent {
            task_id: "generic-1".into(),
            name: "remote.zip".into(),
            url: "https://example.com/remote.zip".into(),
            expected: String::new(),
            source: "downloads-api".into(),
            repo: String::new(),
            tag: String::new(),
            asset_id: 0,
            size: 0,
            ts: crate::now_ms(),
            kind: "generic".into(),
            origin_url: String::new(), mirrors: Vec::new(), attempt: 0,
        });
        let missing_dir = std::env::temp_dir().join("mfl_generic_missing_dir_test");
        let _ = std::fs::remove_dir_all(&missing_dir);
        let ev = event_json("DOWNLOAD_DONE", "generic-1", "remote.zip", &missing_dir);
        assert_eq!(handle_event_inner(&ctx, &ev, 1), "done-generic");
        {
            let store = ctx.lock_intents();
            assert!(store.intents.is_empty(), "generic intent should be consumed");
            assert_eq!(store.results.len(), 1);
            assert_eq!(store.results[0].trust, "skipped");
            assert_eq!(store.results[0].state, "ok");
            assert_eq!(store.results[0].name, "remote.zip");
            assert!(!store.results[0].host.is_empty());
            assert_eq!(store.results[0].reason, "通用下载不做校验");
            assert_eq!(store.results[0].retry, 0);
        }
    }

    #[test]
    fn tasks_endpoints_require_secret_and_validate_action() {
        let s = "s".repeat(32);
        let no_auth = call(test_ctx(&s), "GET /tasks HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(no_auth.starts_with("HTTP/1.1 401"), "{}", no_auth);
        let bad = call(test_ctx(&s), &format!(
            "POST /tasks/action HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, r#"{"id":"a","action":"explode"}"#.len(), r#"{"id":"a","action":"explode"}"#));
        assert!(bad.starts_with("HTTP/1.1 400"), "{}", bad);
        let bad_id = call(test_ctx(&s), &format!(
            "POST /tasks/action HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, r#"{"id":"../x","action":"pause"}"#.len(), r#"{"id":"../x","action":"pause"}"#));
        assert!(bad_id.starts_with("HTTP/1.1 400"), "{}", bad_id);
        let st = call(test_ctx(&s), &format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\n\r\n", s));
        assert!(st.contains("\"tasks\""), "{}", st);
    }

    #[test]
    fn gopeed_create_task_falls_back_without_checksum() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctx = test_ctx(&"s".repeat(32));
        ctx.config.write().unwrap().gopeed_api_url = format!("http://127.0.0.1:{}", port);
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            for i in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 { break; }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let cl = head.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        while buf.len() < pos + 4 + cl {
                            let n2 = stream.read(&mut tmp).unwrap_or(0);
                            if n2 == 0 { break; }
                            buf.extend_from_slice(&tmp[..n2]);
                        }
                        let body = String::from_utf8_lossy(&buf[pos + 4..pos + 4 + cl]).to_string();
                        bodies.push(body);
                        let resp_body = if i == 0 {
                            r#"{"code":1000,"msg":"bad opts"}"#
                        } else {
                            r#"{"code":0,"data":"task-new"}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(), resp_body);
                        let _ = stream.write_all(resp.as_bytes());
                        break;
                    }
                }
            }
            bodies
        });
        let r = gopeed_create_task(
            &ctx, "rid-1",
            r#"{"path":"C:/x","extra":{"checksum":{"algorithm":"sha256","expected":"aa"}}}"#,
            r#"{"path":"C:/x"}"#);
        let bodies = server.join().unwrap();
        let (st, v) = r.expect("fallback should succeed");
        assert_eq!(st, 200);
        assert_eq!(v.get("code").and_then(|c| c.as_i64()), Some(0));
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("checksum"));
        assert!(!bodies[1].contains("checksum"));
    }

    #[test]
    fn tasks_endpoint_offline_reports_gopeed_false() {
        let s = "s".repeat(32);
        let ctx = test_ctx(&s);
        ctx.config.write().unwrap().gopeed_api_url = "http://127.0.0.1:1".into();
        let r = call(ctx, &format!(
            "GET /tasks HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\n\r\n", s));
        assert!(r.starts_with("HTTP/1.1 200"), "{}", r);
        assert!(r.contains("\"ok\":true") && r.contains("\"gopeedOk\":false"), "{}", r);
    }

    #[test]
    fn dispatch_rejects_non_github_origin_url() {
        let s = "s".repeat(32);
        let body = r#"{"finalUrl":"https://ghfast.top/https://github.com/o/r/releases/download/v1/a.zip","originUrl":"https://evil.example/x","expected":"","name":"a.zip"}"#;
        let req = format!(
            "POST /dispatch HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, body.len(), body);
        let r = call(test_ctx(&s), &req);
        assert!(r.starts_with("HTTP/1.1 400"), "{}", r);
        assert!(r.contains("originUrl"), "{}", r);
        assert_eq!(
            resolve_origin_url("https://ghfast.top/https://github.com/o/r/releases/download/v1/a.zip", "").unwrap(),
            "https://github.com/o/r/releases/download/v1/a.zip");
        assert!(resolve_origin_url("https://ghfast.top/x", "https://evil.example/").is_err());
        assert_eq!(resolve_origin_url("https://ghfast.top/x", "").unwrap(), "");
    }

    #[test]
    fn http_generic_dispatch_rejects_bad_input_before_gopeed() {
        let s = "s".repeat(32);
        let send = |body: &str| {
            let req = format!(
                "POST /dispatch HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
                s, body.len(), body);
            call(test_ctx(&s), &req)
        };
        let r = send(r#"{"kind":"generic","finalUrl":"http://example.com/a.zip"}"#);
        assert!(r.starts_with("HTTP/1.1 400"), "{}", r);
        assert!(r.contains("must be https"), "{}", r);
        let r = send(r#"{"kind":"generic","finalUrl":"https://192.168.1.10/a.zip"}"#);
        assert!(r.starts_with("HTTP/1.1 400"), "{}", r);
        assert!(r.contains("private host"), "{}", r);
        let r = send(r#"{"kind":"generic","finalUrl":"https://example.com/a.zip","headers":{"X-Evil":"1"}}"#);
        assert!(r.starts_with("HTTP/1.1 400"), "{}", r);
        assert!(r.contains("header not allowed"), "{}", r);
        let r = send(r#"{"kind":"bogus","finalUrl":"https://example.com/a.zip"}"#);
        assert!(r.starts_with("HTTP/1.1 400"), "{}", r);
        assert!(r.contains("unknown dispatch kind"), "{}", r);
    }

    #[test]
    fn status_exposes_generic_capabilities() {
        let s = "s".repeat(32);
        let r = call(test_ctx(&s), &format!(
            "GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nX-MFL-Client: {}\r\n\r\n", s));
        assert!(r.starts_with("HTTP/1.1 200"), "{}", r);
        assert!(r.contains("dispatch-generic"), "{}", r);
        assert!(r.contains("capabilities"), "{}", r);
    }

    #[test]
    fn generic_dispatch_sends_headers_to_gopeed() {
        use std::io::{Read, Write};
        let s = "s".repeat(32);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let gport = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cap2 = captured.clone();
        let gh = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                let mut bounds = None;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 { break; }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&data[..pos]).to_string();
                        let cl = head.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
                        }).unwrap_or(0);
                        let total = pos + 4 + cl;
                        if data.len() >= total { bounds = Some((pos + 4, total)); break; }
                    }
                }
                let (bstart, bend) = bounds.unwrap_or((data.len(), data.len()));
                let head = String::from_utf8_lossy(&data[..bstart]).to_string();
                let path = head.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("").to_string();
                let body = String::from_utf8_lossy(&data[bstart..bend.min(data.len())]).to_string();
                let resp = if path.contains("/info") {
                    r#"{"code":0,"data":{}}"#.to_string()
                } else if path.contains("/resolve") {
                    r#"{"code":0,"data":{"id":"rid1","res":{"files":[{"name":"file.zip","size":10}]}}}"#.to_string()
                } else {
                    r#"{"code":0,"data":"task-1"}"#.to_string()
                };
                cap2.lock().unwrap().push((path, body));
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", resp.len(), resp);
            }
        });
        let mut ctx = test_ctx(&s);
        {
            let mut c = Config::default();
            c.client_secret = s.clone();
            c.api_token = "test-token-12345".into();
            c.gopeed_auto_launch = false;
            c.gopeed_auto_exit = false;
            c.gopeed_api_url = format!("http://127.0.0.1:{}", gport);
            ctx.config = RwLock::new(c);
        }
        let body = r#"{"kind":"generic","finalUrl":"https://example.com/file.zip","name":"file.zip","headers":{"Cookie":"sid=1","Referer":"https://example.com/"},"source":"sniff"}"#;
        let req = format!(
            "POST /dispatch HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, body.len(), body);
        let r = call(ctx, &req);
        assert!(r.starts_with("HTTP/1.1 200"), "{}", r);
        assert!(r.contains("task-1"), "{}", r);
        gh.join().unwrap();
        let reqs = captured.lock().unwrap();
        let paths: Vec<String> = reqs.iter().map(|x| x.0.clone()).collect();
        assert!(paths.iter().any(|p| p.starts_with("/api/v1/info")), "{:?}", paths);
        assert!(paths.iter().any(|p| p.starts_with("/api/v1/resolve")), "{:?}", paths);
        assert!(paths.iter().any(|p| p.starts_with("/api/v1/tasks")), "{:?}", paths);
        let resolve_body = &reqs.iter().find(|x| x.0.starts_with("/api/v1/resolve")).unwrap().1;
        let v: serde_json::Value = serde_json::from_str(resolve_body).unwrap();
        assert_eq!(v["req"]["url"], "https://example.com/file.zip");
        assert_eq!(v["req"]["extra"]["header"]["Cookie"], "sid=1");
        assert_eq!(v["req"]["extra"]["header"]["Referer"], "https://example.com/");
        assert_eq!(v["req"]["extra"]["header"]["Accept-Encoding"], "identity");
        let task_body = &reqs.iter().find(|x| x.0.starts_with("/api/v1/tasks")).unwrap().1;
        let tv: serde_json::Value = serde_json::from_str(task_body).unwrap();
        assert_eq!(tv["rid"], "rid1");
    }

    fn event_json(event: &str, task_id: &str, name: &str, dir: &std::path::Path) -> String {
        serde_json::json!({
            "event": event,
            "time": crate::now_ms(),
            "payload": { "task": {
                "id": task_id,
                "name": name,
                "meta": {
                    "req": {
                        "rawUrl": "https://github.com/o/r/releases/download/v1/a.zip",
                        "url": "https://ghfast.top/https://github.com/o/r/releases/download/v1/a.zip"
                    },
                    "opts": { "name": name, "path": dir.to_string_lossy() },
                    "res": { "size": 3, "files": [{ "name": name }] }
                }
            }}
        }).to_string()
    }

    fn put_intent(ctx: &Context, task_id: &str, name: &str) {
        ctx.lock_intents().put(Intent {
            task_id: task_id.into(),
            name: name.into(),
            url: "https://github.com/o/r/releases/download/v1/a.zip".into(),
            expected: String::new(),
            source: String::new(),
            repo: String::new(),
            tag: String::new(),
            asset_id: 0,
            size: 0,
            ts: crate::now_ms(),
            kind: String::new(),
            origin_url: String::new(), mirrors: Vec::new(), attempt: 0,
        });
    }

    #[test]
    fn download_error_keeps_intent_and_emits_result() {
        let ctx = test_ctx(&"s".repeat(32));
        put_intent(&ctx, "t-err", "a.zip");
        let r = handle_event(&ctx, &event_json("DOWNLOAD_ERROR", "t-err", "a.zip", &ctx.download_dir));
        assert_eq!(r, "written");
        assert!(ctx.peek_intent("t-err").is_some(), "DOWNLOAD_ERROR 不应消费意图");
        {
            let res = ctx.lock_intents().results.clone();
            assert_eq!(res[0].state, "fail");
            assert_eq!(res[0].trust, "");
        }
        // Gopeed 重试同一 task.id 成功后应继续校验并消费意图
        std::fs::write(ctx.download_dir.join("a.zip"), b"abc").unwrap();
        let r2 = handle_event_inner(&ctx, &event_json("DOWNLOAD_DONE", "t-err", "a.zip", &ctx.download_dir), 0);
        assert_eq!(r2, "done");
        assert!(ctx.peek_intent("t-err").is_none());
        let res = ctx.lock_intents().results.clone();
        assert_eq!(res[0].state, "ok");
        assert_eq!(res[0].trust, "none");
        assert_eq!(res[0].actual, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let r3 = handle_event_inner(&ctx, &event_json("DOWNLOAD_DONE", "t-err", "a.zip", &ctx.download_dir), 0);
        assert_eq!(r3, "duplicate");
    }

    #[test]
    fn done_missing_file_reports_error_and_keeps_intent_for_retry() {
        let ctx = test_ctx(&"s".repeat(32));
        put_intent(&ctx, "t-miss", "m.zip");
        let r = handle_event_inner(&ctx, &event_json("DOWNLOAD_DONE", "t-miss", "m.zip", &ctx.download_dir), 0);
        assert_eq!(r, "done-no-file");
        {
            let res = ctx.lock_intents().results.clone();
            assert_eq!(res[0].state, "fail");
            assert_eq!(res[0].trust, "error");
            assert_eq!(res[0].actual, "");
        }
        assert!(ctx.peek_intent("t-miss").is_some(), "校验失败必须保留意图");
        std::fs::write(ctx.download_dir.join("m.zip"), b"abc").unwrap();
        let r2 = handle_event_inner(&ctx, &event_json("DOWNLOAD_DONE", "t-miss", "m.zip", &ctx.download_dir), 0);
        assert_eq!(r2, "done");
        assert!(ctx.peek_intent("t-miss").is_none());
        let res = ctx.lock_intents().results.clone();
        assert_eq!(res[0].trust, "none");
        assert_eq!(res[0].actual.len(), 64);
    }

    #[test]
    fn done_finds_renamed_copy_in_download_dir() {
        let ctx = test_ctx(&"s".repeat(32));
        put_intent(&ctx, "t-ren", "app.zip");
        std::fs::write(ctx.download_dir.join("app (1).zip"), b"abc").unwrap();
        let r = handle_event_inner(&ctx, &event_json("DOWNLOAD_DONE", "t-ren", "app.zip", &ctx.download_dir), 0);
        assert_eq!(r, "done");
        assert!(ctx.peek_intent("t-ren").is_none());
        let res = ctx.lock_intents().results.clone();
        assert_eq!(res[0].actual.len(), 64);
        assert_eq!(res[0].trust, "none");
        assert!(is_renamed_variant("app (12).zip", "app", ".zip"));
        assert!(is_renamed_variant("app_2.zip", "app", ".zip"));
        assert!(!is_renamed_variant("app-other.zip", "app", ".zip"));
    }

    fn gopeed_tasks_server(body: &'static str) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = thread::spawn(move || {
            if let Ok((mut conn, _)) = listener.accept() {
                let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = [0u8; 8192];
                let _ = conn.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body);
                let _ = conn.write_all(resp.as_bytes());
            }
        });
        (port, h)
    }

    #[test]
    fn idle_exit_only_terminates_managed_gopeed_when_all_tasks_terminal() {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let src = PathBuf::from(root).join(r"System32\PING.EXE");
        if !src.is_file() { return; }
        // 用改名为 gopeed.exe 的 ping 进程模拟托管实例，避免影响开发机上真实的 Gopeed
        let exe_dir = unique_dir();
        let fake_exe = exe_dir.join("gopeed.exe");
        std::fs::copy(&src, &fake_exe).unwrap();
        let pid = crate::gopeed::launch_process(&fake_exe, Some("-n 60 127.0.0.1")).unwrap();
        let ctx = test_ctx(&"s".repeat(32));
        ctx.config.write().unwrap().gopeed_auto_exit = true;
        {
            let mut st = ctx.lock_state();
            st.managed_pid = pid;
            st.managed_since = crate::now_ms();
            st.save(&ctx.state_file);
        }

        // 还有运行中的任务：不能结束进程
        let (port, h) = gopeed_tasks_server(r#"{"code":0,"data":[{"status":"running"}]}"#);
        ctx.config.write().unwrap().gopeed_api_url = format!("http://127.0.0.1:{}", port);
        maybe_exit_idle_gopeed(&ctx, "test-busy");
        h.join().unwrap();
        assert!(crate::gopeed::is_process_alive(pid));
        assert_eq!(ctx.lock_state().managed_pid, pid);

        // 暂停中的任务也算未完成
        let (port, h) = gopeed_tasks_server(r#"{"code":0,"data":[{"status":"pause"}]}"#);
        ctx.config.write().unwrap().gopeed_api_url = format!("http://127.0.0.1:{}", port);
        maybe_exit_idle_gopeed(&ctx, "test-pause");
        h.join().unwrap();
        assert!(crate::gopeed::is_process_alive(pid));

        // 全部终态：结束托管进程并清除 PID
        let (port, h) = gopeed_tasks_server(r#"{"code":0,"data":[{"status":"done"},{"status":"error"}]}"#);
        ctx.config.write().unwrap().gopeed_api_url = format!("http://127.0.0.1:{}", port);
        maybe_exit_idle_gopeed(&ctx, "test-done");
        h.join().unwrap();
        assert!(!crate::gopeed::is_process_alive(pid));
        assert_eq!(ctx.lock_state().managed_pid, 0);

        let _ = std::fs::remove_dir_all(&exe_dir);
    }

    #[test]
    fn status_is_not_blocked_by_slow_gopeed_dispatch() {
        let s = "s".repeat(32);
        let fake = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = fake.local_addr().unwrap().port();
        let slow = thread::spawn(move || {
            if let Ok((mut conn, _)) = fake.accept() {
                let _ = conn.set_read_timeout(Some(Duration::from_millis(50)));
                let mut buf = [0u8; 4096];
                let _ = conn.read(&mut buf);
                thread::sleep(Duration::from_millis(700));
                let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let ctx = test_ctx(&s);
        ctx.config.write().unwrap().gopeed_api_url = format!("http://127.0.0.1:{}", port);
        let ctx = Arc::new(ctx);
        let c2 = ctx.clone();
        let disp = thread::spawn(move || {
            let body = r#"{"finalUrl":"https://github.com/o/r/releases/download/v1/a.zip","name":"a.zip","expected":""}"#;
            handle_dispatch(&c2, body, "")
        });
        thread::sleep(Duration::from_millis(150));
        let t0 = std::time::Instant::now();
        let status = handle_status(&ctx, "");
        let dt = t0.elapsed();
        assert!(dt < Duration::from_millis(200), "/status 被慢 dispatch 阻塞: {:?}", dt);
        assert!(String::from_utf8_lossy(&status).contains("\"ready\":true"));
        let d = disp.join().unwrap();
        assert!(String::from_utf8_lossy(&d).starts_with("HTTP/1.1 502"));
        slow.join().unwrap();
    }

    fn call_shared(ctx: &Arc<Context>, raw_req: &str) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let c2 = ctx.clone();
        let h = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            handle_conn(s, c2);
        });
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.write_all(raw_req.as_bytes()).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        h.join().unwrap();
        out
    }

    fn json_body(resp: &str) -> serde_json::Value {
        let body = resp.split("\r\n\r\n").nth(1).unwrap_or("");
        serde_json::from_str(body).unwrap_or(serde_json::Value::Null)
    }

    #[test]
    fn config_api_requires_secret_hides_token_and_hot_reloads() {
        let s = "c".repeat(32);
        let ctx = Arc::new(test_ctx(&s));
        let dir = ctx.download_dir.clone();
        let fake_exe = dir.join("gopeed.exe");
        std::fs::write(&fake_exe, b"stub").unwrap();

        let unauth = call_shared(&ctx, "GET /config HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(unauth.starts_with("HTTP/1.1 401"), "{}", unauth);

        let get = call_shared(&ctx, &format!(
            "GET /config HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\n\r\n", s));
        assert!(get.starts_with("HTTP/1.1 200"), "{}", get);
        let v = json_body(&get);
        assert_eq!(v["gopeedAutoLaunch"], false);
        assert_eq!(v["gopeedAutoExit"], false);
        assert_eq!(v["startupToast"], true);
        assert_eq!(v["apiTokenConfigured"], true);
        assert!(v["gopeedPath"].as_str().unwrap().is_empty());
        // 只回是否已配置，绝不回传令牌明文或密文
        assert!(!get.contains("test-token-12345"));
        assert!(!get.contains("dpapi:"));

        let body = serde_json::json!({
            "gopeedPath": fake_exe.to_string_lossy(),
            "gopeedAutoLaunch": true,
            "gopeedAutoExit": true,
            "startupToast": false,
            "downloadDir": dir.to_string_lossy(),
            "gopeedApiUrl": "http://127.0.0.1:9999",
            "apiToken": "new-token-123456"
        }).to_string();
        let post = call_shared(&ctx, &format!(
            "POST /config HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, body.len(), body));
        assert!(post.starts_with("HTTP/1.1 200"), "{}", post);
        let pv = json_body(&post);
        assert_eq!(pv["saved"], true);
        assert_eq!(pv["startupToast"], false);
        assert_eq!(pv["gopeedAutoLaunch"], true);
        assert_eq!(pv["gopeedResolved"].as_str().unwrap().to_lowercase(),
            fake_exe.to_string_lossy().to_lowercase());
        assert!(!post.contains("new-token-123456"));
        assert!(!post.contains("dpapi:"));

        // 内存配置热更新 + 同一份 config.json 落盘（与 exe 配置窗口/手工编辑共用）
        let live = ctx.cfg();
        assert!(live.gopeed_auto_launch);
        assert!(live.gopeed_auto_exit);
        assert!(!live.startup_toast);
        assert!(live.api_token.starts_with("dpapi:"));
        assert!(live.token_configured());
        assert_eq!(live.resolved_api_token(), "new-token-123456");
        let saved = Config::load(&ctx.config_file);
        assert_eq!(saved.gopeed_path, fake_exe.to_string_lossy());
        assert!(!saved.startup_toast);
        assert_eq!(saved.resolved_api_token(), "new-token-123456");
        assert_eq!(saved.client_secret, s);

        // snake_case 别名也接受
        let body2 = r#"{"gopeed_auto_exit":false}"#;
        let post2 = call_shared(&ctx, &format!(
            "POST /config HTTP/1.1\r\nHost: 127.0.0.1\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, body2.len(), body2));
        assert!(post2.starts_with("HTTP/1.1 200"), "{}", post2);
        assert!(!ctx.cfg().gopeed_auto_exit);

        // 不存在的路径整单拒绝，已保存配置不变
        let bad = r#"{"gopeedPath":"Z:\\no-such-dir\\gopeed.exe","startupToast":true}"#;
        let bad_resp = call_shared(&ctx, &format!(
            "POST /config HTTP/1.1\r\nHost: 127.0.0.1\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, bad.len(), bad));
        assert!(bad_resp.starts_with("HTTP/1.1 400"), "{}", bad_resp);
        assert!(bad_resp.contains("gopeed-path-not-found"));
        assert!(!ctx.cfg().startup_toast, "非法补丁不应部分生效");
        assert_eq!(Config::load(&ctx.config_file).gopeed_path, fake_exe.to_string_lossy());
    }

    #[test]
    fn config_api_saves_browser_prefs_and_browsers_endpoint_requires_secret() {
        let s = "d".repeat(32);
        let ctx = Arc::new(test_ctx(&s));

        let unauth = call_shared(&ctx, "GET /browsers HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(unauth.starts_with("HTTP/1.1 401"), "{}", unauth);
        let web = call_shared(&ctx, "GET /browsers HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n");
        assert!(web.starts_with("HTTP/1.1 403"), "{}", web);

        let get = call_shared(&ctx, &format!(
            "GET /browsers HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abc\r\nX-MFL-Client: {}\r\n\r\n", s));
        assert!(get.starts_with("HTTP/1.1 200"), "{}", get);
        let v = json_body(&get);
        assert_eq!(v["ok"], true);
        assert_eq!(v["wantedVersion"], crate::browser_ext::wanted_version());
        assert!(v["instances"].is_array());

        let body = r#"{"browserInstall":{"firefox-0000000000000001":false},"browserDismiss":["firefox-0000000000000001"]}"#;
        let post = call_shared(&ctx, &format!(
            "POST /config HTTP/1.1\r\nHost: 127.0.0.1\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, body.len(), body));
        assert!(post.starts_with("HTTP/1.1 200"), "{}", post);
        let live = ctx.cfg();
        assert!(!live.browser_prefs.enabled("firefox-0000000000000001"));
        assert!(live.browser_prefs.dismissed("firefox-0000000000000001"));
        let saved = Config::load(&ctx.config_file);
        assert!(!saved.browser_prefs.enabled("firefox-0000000000000001"));
        assert!(saved.browser_prefs.dismissed("firefox-0000000000000001"));

        // 重新勾选：移除禁用记录，恢复缺省 true
        let body2 = r#"{"browserInstall":{"firefox-0000000000000001":true}}"#;
        let post2 = call_shared(&ctx, &format!(
            "POST /config HTTP/1.1\r\nHost: 127.0.0.1\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, body2.len(), body2));
        assert!(post2.starts_with("HTTP/1.1 200"), "{}", post2);
        assert!(ctx.cfg().browser_prefs.enabled("firefox-0000000000000001"));
        assert!(ctx.cfg().browser_prefs.install.is_empty());

        // 非法 key 整单拒绝
        let bad = r#"{"browserInstall":{"":false}}"#;
        let bad_resp = call_shared(&ctx, &format!(
            "POST /config HTTP/1.1\r\nHost: 127.0.0.1\r\nX-MFL-Client: {}\r\nContent-Length: {}\r\n\r\n{}",
            s, bad.len(), bad));
        assert!(bad_resp.starts_with("HTTP/1.1 400"), "{}", bad_resp);
    }

    #[test]
    fn config_patch_validates_fields() {
        let mut cfg = Config::default();
        assert!(apply_config_patch(&mut cfg, &ConfigPatch {
            gopeed_api_url: Some("http://evil.example:9999".into()), ..Default::default()
        }).is_err());
        assert!(apply_config_patch(&mut cfg, &ConfigPatch {
            gopeed_api_url: Some("https://127.0.0.1:9999".into()), ..Default::default()
        }).is_err());
        assert!(apply_config_patch(&mut cfg, &ConfigPatch {
            download_dir: Some("Z:\\no-such-dir-mfl".into()), ..Default::default()
        }).is_err());
        assert!(apply_config_patch(&mut cfg, &ConfigPatch {
            api_token: Some("short".into()), ..Default::default()
        }).is_err());
        assert!(apply_config_patch(&mut cfg, &ConfigPatch {
            api_token: Some("has space 12345".into()), ..Default::default()
        }).is_err());
        assert!(apply_config_patch(&mut cfg, &ConfigPatch {
            api_token: Some("dpapi:AAAA".into()), ..Default::default()
        }).is_err());

        assert!(apply_config_patch(&mut cfg, &ConfigPatch {
            gopeed_api_url: Some(" http://localhost:9999/ ".into()),
            download_dir: Some("".into()),
            startup_toast: Some(false),
            ..Default::default()
        }).is_ok());
        assert_eq!(cfg.gopeed_api_url, "http://localhost:9999");
        assert_eq!(cfg.download_dir, "");
        assert!(!cfg.startup_toast);
        assert!(cfg.api_token.is_empty(), "空令牌表示不修改");
    }
}
