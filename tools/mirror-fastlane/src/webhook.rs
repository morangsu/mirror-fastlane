use serde::Deserialize;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::config::Config;
use crate::intents::{Intent, IntentStore, ResultEntry};
use crate::{log, write_outbox_line, MirrorStat, RecentEvent, State};

const MAX_CONCURRENT: usize = 64;
const CLIENT_HEADER: &str = "x-mfl-client";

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
    pub config: Config,
    pub intents: IntentStore,
    pub state: State,
    pub gopeed_api_ok: Arc<AtomicBool>,
}

impl Context {
    pub fn emit(&self, title: &str, body: &str) {
        crate::verify::notify(self.no_notify, title, body);
    }

    fn save_all(&self) {
        self.state.save(&self.state_file);
        self.intents.save(&self.intent_file);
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

fn gopeed_api(ctx: &Context, method: &str, path: &str, body: &[u8]) -> Option<(u32, serde_json::Value)> {
    let (host, port) = gopeed_target(&ctx.config.gopeed_api_url)?;
    let mut headers = format!("X-Api-Token: {}\r\n", ctx.config.resolved_api_token());
    if !body.is_empty() { headers.push_str("Content-Type: application/json\r\n"); }
    let r = crate::platform::http_request(&host, port, false, method, path, &headers, body, 6000)?;
    let v = serde_json::from_slice::<serde_json::Value>(&r.body).ok()?;
    Some((r.status, v))
}

fn handle_dispatch(ctx: &mut Context, raw: &str, cors: &str) -> Vec<u8> {
    if !ctx.config.direct_mode || !ctx.config.token_configured() {
        return json_err("403 Forbidden", "direct mode disabled", cors);
    }
    let Ok(req) = serde_json::from_str::<DispatchRequest>(raw) else {
        return json_err("400 Bad Request", "invalid dispatch payload", cors);
    };
    let url = req.url().trim();
    if !allowed_final_url(url, &ctx.mirror_hosts) {
        return json_err("400 Bad Request", "finalUrl host not allowlisted", cors);
    }
    if !req.expected.is_empty() && (req.expected.len() != 64 || !req.expected.chars().all(|c| c.is_ascii_hexdigit())) {
        return json_err("400 Bad Request", "invalid expected hash", cors);
    }
    let dl_dir = if ctx.config.download_dir.trim().is_empty() {
        ctx.download_dir.to_string_lossy().to_string()
    } else { ctx.config.download_dir.clone() };
    let opts = format!("{{\"path\":{}}}", serde_json::to_string(&dl_dir).unwrap_or_default());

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

    let task_body = format!("{{\"rid\":{},\"opts\":{}}}",
        serde_json::to_string(&rid).unwrap_or_default(), opts);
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

    ctx.intents.put(Intent {
        task_id: task_id.clone(), name, url: url.to_string(),
        expected: req.expected.to_ascii_lowercase(), source: req.source,
        repo: req.repo, tag: req.tag, asset_id: req.asset_id, size: req.size,
        ts: if req.ts > 0 { req.ts } else { crate::now_ms() },
    });
    ctx.save_all();
    log(&ctx.log_file, &format!("DISPATCH ok task_id={}", task_id));
    json_ok(&serde_json::json!({"taskId": task_id}), cors)
}

fn handle_status(ctx: &Context, cors: &str) -> Vec<u8> {
    json_ok(&serde_json::json!({
        "name": "Mirror Fastlane",
        "version": "1.0.0",
        "ready": ctx.config.direct_mode && ctx.config.token_configured() && ctx.config.secret_configured(),
        "directMode": ctx.config.direct_mode,
        "tokenConfigured": ctx.config.token_configured(),
        "needsSecret": !ctx.config.secret_configured(),
        "gopeedApiOk": ctx.gopeed_api_ok.load(Ordering::Relaxed),
    }), cors)
}

fn handle_results(ctx: &Context, query: &str, cors: &str) -> Vec<u8> {
    let since = query.split('?').nth(1).unwrap_or("")
        .split('&').find_map(|kv| kv.strip_prefix("since="))
        .and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    json_ok(&ctx.intents.results_since(since), cors)
}

pub fn handle_event(ctx: &mut Context, raw: &str) -> String {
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
    let intent = if task_id.is_empty() { None } else { ctx.intents.take(&task_id) };
    if intent.is_none() {
        return "no-intent".into();
    }
    let ts = if ev.time > 0 { ev.time } else { crate::now_ms() };
    let name = if !task.meta.opts.name.is_empty() { task.meta.opts.name.clone() }
        else { task.name.clone() };
    ctx.state.updated_at = ts;

    if ev.event == "DOWNLOAD_ERROR" {
        if !task_id.is_empty() && ctx.state.error_ids.iter().any(|x| x == &task_id) {
            return "duplicate".into();
        }
        let file_path = task_file_path(&task);
        let path_str = file_path.as_ref().map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "<下载失败>".into());
        write_outbox_line(&ctx.outbox, &path_str, "", "fail", "");
        ctx.emit("下载失败", "本次下载未完成，未做哈希校验");
        State::push_id(&mut ctx.state.error_ids, &task_id);
        if ctx.mirror_hosts.iter().any(|m| m == &host) {
            let m = ctx.state.mirrors.entry(host.clone()).or_insert_with(MirrorStat::default);
            m.failures += 1;
            m.last_at = ts;
            m.last_name = name.clone();
            m.last_url = url.clone();
        }
        ctx.state.push_recent(RecentEvent { ts, event: ev.event.clone(), name: name.clone(), host: host.clone(), url });
        ctx.intents.push_result(ResultEntry { task_id: task_id.clone(), name: name.clone(),
            actual: String::new(), state: "fail".into(), trust: String::new(), ts });
        ctx.save_all();
        log(&ctx.log_file, &format!("DOWNLOAD_ERROR written task={} host={} outbox={}", task_id, host, path_str));
        return "written".into();
    }

    // DOWNLOAD_DONE
    if !task_id.is_empty() && ctx.state.done_ids.iter().any(|x| x == &task_id) {
        return "duplicate".into();
    }
    if ctx.mirror_hosts.iter().any(|m| m == &host) {
        let m = ctx.state.mirrors.entry(host.clone()).or_insert_with(MirrorStat::default);
        m.failures = 0;
        m.last_success_at = ts;
    }
    State::push_id(&mut ctx.state.done_ids, &task_id);
    ctx.state.push_recent(RecentEvent { ts, event: ev.event.clone(), name: name.clone(), host: host.clone(), url });
    ctx.save_all();

    let Some(file_path) = task_file_path(&task) else {
        log(&ctx.log_file, "DOWNLOAD_DONE done-no-path");
        return "done-no-path".into();
    };
    for _ in 0..15 {
        if file_path.is_file() && std::fs::metadata(&file_path).map(|m| m.len() > 0).unwrap_or(false) { break; }
        thread::sleep(Duration::from_millis(200));
    }
    if !file_path.is_file() {
        log(&ctx.log_file, &format!("DONE skipped (file not ready) {}", file_path.display()));
        return "done-no-file".into();
    }
    let i = intent.as_ref().unwrap();
    let outcome = crate::verify::verify_with_intent(&file_path, &i.name, i, &ctx.outbox,
        ctx.token_file.as_deref(), &ctx.default_token_file, &ctx.log_file, ctx.no_net, ctx.no_notify);
    let (actual, state, trust) = match &outcome {
        Some(o) => (o.actual.clone(),
            if matches!(o.trust.verdict.as_str(), "fail" | "conflict") { o.trust.verdict.clone() } else { "ok".into() },
            o.trust.verdict.clone()),
        None => (String::new(), String::new(), String::new()),
    };
    if outcome.is_some() {
        ctx.intents.push_result(ResultEntry { task_id: task_id.clone(), name: name.clone(),
            actual, state, trust: trust.clone(), ts: crate::now_ms() });
        ctx.save_all();
        log(&ctx.log_file, &format!("DONE hook {} ({}) source=intent", file_path.display(), trust));
    } else {
        log(&ctx.log_file, &format!("DONE hook skipped (no task) {}", file_path.display()));
    }
    "done".into()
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

fn handle_conn(mut stream: std::net::TcpStream, ctx: Arc<Mutex<Context>>) {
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
    let ext_endpoint = path.starts_with("/status") || path.starts_with("/result") || path.starts_with("/dispatch");
    let secret_ok = match ctx.lock() {
        Ok(c) => secret_matches(c.config.client_secret.trim(), &client),
        Err(_) => false,
    };

    let resp = if method == "OPTIONS" {
        if origin.is_some() { response("204 No Content", "", &cors, "") }
        else { response("403 Forbidden", "origin required", "", "") }
    } else if ext_endpoint && !secret_ok {
        json_err("401 Unauthorized", "invalid client secret", &cors)
    } else if method == "GET" && path.starts_with("/status") {
        match ctx.lock() { Ok(c) => handle_status(&c, &cors), Err(_) => json_err("500 Internal Server Error", "lock", &cors) }
    } else if method == "GET" && path.starts_with("/result") {
        match ctx.lock() { Ok(c) => handle_results(&c, &path, &cors), Err(_) => json_err("500 Internal Server Error", "lock", &cors) }
    } else if method == "POST" && path.starts_with("/dispatch") {
        match ctx.lock() { Ok(mut c) => handle_dispatch(&mut c, &body, &cors), Err(_) => json_err("500 Internal Server Error", "lock", &cors) }
    } else if method == "POST" {
        let reason = match ctx.lock() { Ok(mut c) => handle_event(&mut c, &body), Err(_) => "lock-error".into() };
        let _ = reason;
        response("200 OK", "ok", &cors, "")
    } else {
        response("405 Method Not Allowed", "POST only", &cors, "")
    };
    let _ = stream.write_all(&resp);
}

pub fn serve(ctx: Context, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    log(&ctx.log_file, &format!("listening http://127.0.0.1:{} outbox={} mirrors={}",
        port, ctx.outbox.display(), ctx.mirror_hosts.len()));
    let ctx = Arc::new(Mutex::new(ctx));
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
        let dir = std::env::temp_dir().join("mfl_http_auth_test");
        let _ = std::fs::create_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.client_secret = secret.into();
        cfg.api_token = "test-token-12345".into();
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
            config: cfg,
            intents: IntentStore::default(),
            state: State::default(),
            gopeed_api_ok: Arc::new(AtomicBool::new(false)),
        }
    }

    fn call(ctx: Context, raw_req: &str) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctx = Arc::new(Mutex::new(ctx));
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
}
