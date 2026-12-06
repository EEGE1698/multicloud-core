//! 測試用 HTTP 橋：把 `App::call` 開在 127.0.0.1 上，並提供介面的靜態檔，讓瀏覽器（Playwright）
//! 跟視窗版跑同一份前端、同一套後端。只聽本機，每個 API 請求要帶啟動時印出的權杖。
//!
//! ```text
//! mcm-devserver --ui mcm-gui/ui --port 0 [--config DIR] [--state DIR]
//! ```

use mcm_app::{App, AppOptions};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response, Server};

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("header")
}

fn respond_json(req: Request, status: u16, v: &Value) {
    let body = serde_json::to_vec(v).unwrap_or_default();
    let _ = req.respond(
        Response::from_data(body)
            .with_status_code(status)
            .with_header(header("Content-Type", "application/json; charset=utf-8"))
            .with_header(header("Cache-Control", "no-store")),
    );
}

fn content_type(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn query_param(q: &str, key: &str) -> Option<String> {
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

fn handle(mut req: Request, app: &App, ui: &Path, token: &str) {
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    if let Some(api) = path.strip_prefix("/api/") {
        let given = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("X-MCM-Token"))
            .map(|h| h.value.as_str().to_string())
            .or_else(|| query_param(query, "token"));
        if given.as_deref() != Some(token) {
            return respond_json(
                req,
                403,
                &json!({"error": {"code": "forbidden", "message": "權杖不對"}}),
            );
        }
        match (req.method(), api) {
            (Method::Post, "call") => {
                let mut body = String::new();
                if req.as_reader().read_to_string(&mut body).is_err() {
                    return respond_json(
                        req,
                        400,
                        &json!({"error": {"code": "bad_request", "message": "讀不到內容"}}),
                    );
                }
                let v: Value = match serde_json::from_str(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        return respond_json(
                            req,
                            400,
                            &json!({"error": {"code": "bad_request", "message": e.to_string()}}),
                        )
                    }
                };
                let cmd = v["cmd"].as_str().unwrap_or("").to_string();
                let args = v.get("args").cloned().unwrap_or(json!({}));
                match app.call(&cmd, args) {
                    Ok(r) => respond_json(req, 200, &json!({ "ok": r })),
                    Err(e) => respond_json(req, 200, &json!({ "error": e })),
                }
            }
            (Method::Get, "events") => {
                let after = query_param(query, "after")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let b = app.events().wait_since(after, Duration::from_secs(20));
                respond_json(req, 200, &serde_json::to_value(b).unwrap_or_default());
            }
            _ => respond_json(
                req,
                404,
                &json!({"error": {"code": "not_found", "message": "沒有這個 API"}}),
            ),
        }
        return;
    }
    // 靜態檔：不准往上跳出 ui 資料夾。
    let rel = if path == "/" {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    let rel = PathBuf::from(rel);
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        let _ = req.respond(Response::from_string("forbidden").with_status_code(403));
        return;
    }
    let file = ui.join(&rel);
    match std::fs::read(&file) {
        Ok(data) => {
            let _ = req.respond(
                Response::from_data(data)
                    .with_header(header("Content-Type", content_type(&file)))
                    .with_header(header("Cache-Control", "no-store")),
            );
        }
        Err(_) => {
            let _ = req.respond(Response::from_string("not found").with_status_code(404));
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |k: &str| {
        args.iter()
            .position(|a| a == k)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let ui = PathBuf::from(get("--ui").unwrap_or_else(|| "mcm-gui/ui".into()));
    let port: u16 = get("--port").and_then(|p| p.parse().ok()).unwrap_or(0);
    let mut opts = AppOptions::default_paths();
    if let Some(c) = get("--config") {
        opts.config_dir = PathBuf::from(c);
    }
    if let Some(s) = get("--state") {
        opts.state_base = Some(PathBuf::from(s));
    }
    if let Some(b) = get("--rclone-download-base") {
        opts.rclone_download_base = b;
    }
    if args.iter().any(|a| a == "--no-rclone-path") {
        opts.rclone_search_path = false;
    }
    let token = get("--token").unwrap_or_else(mcm_app::fsops::unique_suffix);
    let app = App::new(opts).unwrap_or_else(|e| {
        eprintln!("啟動失敗：{e}");
        std::process::exit(1);
    });
    let server = Server::http(("127.0.0.1", port)).unwrap_or_else(|e| {
        eprintln!("開不了連接埠：{e}");
        std::process::exit(1);
    });
    let actual = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .unwrap_or(port);
    println!("http://127.0.0.1:{actual}/?token={token}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    for req in server.incoming_requests() {
        let app = app.clone();
        let ui = ui.clone();
        let token = token.clone();
        std::thread::spawn(move || handle(req, &app, &ui, &token));
    }
}
