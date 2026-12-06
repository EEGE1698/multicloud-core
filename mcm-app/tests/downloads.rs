//! 下載中心：用本機的假網站、本機做種的 BT、rclone 的本機雲（alias），跑 `App::call` 的整個流程。
//! 不連外網。雲端目的地需要 rclone（沒有就跳過那幾段）。

use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use mcm_app::bt::BtConfig;
use mcm_app::{App, AppOptions};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn have_rclone() -> bool {
    std::process::Command::new("rclone").arg("version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed)).collect()
}

/// 慢慢送的內容（測暫停、取消、續傳）。
struct Slow {
    data: Vec<u8>,
    pos: usize,
}

impl Read for Slow {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(15));
        let n = buf.len().min(16 * 1024).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn header(name: &str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
}

/// 假網站：檔案（支援 Range）、Content-Disposition、內嵌影片的網頁、要密碼的網頁、慢慢送的大檔案。
fn site(files: HashMap<String, Vec<u8>>) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let files = Arc::new(files);
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let files = files.clone();
            std::thread::spawn(move || {
                let url = req.url().to_string();
                let path = url.split('?').next().unwrap_or("").to_string();
                let range = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Range"))
                    .and_then(|h| h.value.as_str().strip_prefix("bytes=").map(|v| v.trim_end_matches('-').parse::<usize>().unwrap_or(0)));
                let cookie_ok = req.headers().iter().any(|h| h.field.equiv("Cookie") && h.value.as_str().contains("ok=1"));
                let html = |s: String| tiny_http::Response::from_string(s).with_header(header("Content-Type", "text/html; charset=utf-8"));
                let form = r#"<html><body><form method="post" action="/unlock"><input type="hidden" name="token" value="t1"><input type="password" name="pw"><button name="go" value="1">OK</button></form></body></html>"#;
                match (req.method().as_str(), path.as_str()) {
                    ("GET", p) if p.starts_with("/files/") || p == "/slow.bin" || p == "/dispo" => {
                        let key = p.trim_start_matches('/').to_string();
                        let Some(body) = files.get(&key).cloned() else {
                            let _ = req.respond(tiny_http::Response::from_string("nope").with_status_code(404));
                            return;
                        };
                        let start = range.unwrap_or(0).min(body.len());
                        if range.is_some() && start >= body.len() {
                            let _ = req.respond(
                                tiny_http::Response::from_string("")
                                    .with_status_code(416)
                                    .with_header(header("Content-Range", &format!("bytes */{}", body.len()))),
                            );
                            return;
                        }
                        let part = body[start..].to_vec();
                        let len = part.len();
                        let mut headers = vec![header("Content-Type", "application/octet-stream"), header("Accept-Ranges", "bytes")];
                        if p == "/dispo" {
                            headers.push(header("Content-Disposition", "attachment; filename=\"x.pdf\"; filename*=UTF-8''%E5%A0%B1%E5%91%8A.pdf"));
                        }
                        let status = if range.is_some() {
                            headers.push(header("Content-Range", &format!("bytes {start}-{}/{}", body.len() - 1, body.len())));
                            206
                        } else {
                            200
                        };
                        let reader: Box<dyn Read + Send> = if p == "/slow.bin" { Box::new(Slow { data: part, pos: 0 }) } else { Box::new(std::io::Cursor::new(part)) };
                        let _ = req.respond(tiny_http::Response::new(tiny_http::StatusCode(status), headers, reader, Some(len), None));
                    }
                    ("GET", "/page") => {
                        let _ = req.respond(html(r#"<html><head><title>x</title></head><body><p>影片：</p><video controls src="/files/clip.mp4"></video></body></html>"#.into()));
                    }
                    ("GET", "/locked") => {
                        let body = if cookie_ok { r#"<video><source src="/files/secret.mp4" type="video/mp4"></video>"#.to_string() } else { form.to_string() };
                        let _ = req.respond(html(body));
                    }
                    ("POST", "/unlock") => {
                        let mut b = String::new();
                        let _ = req.as_reader().read_to_string(&mut b);
                        if b.contains("pw=right") && b.contains("token=t1") && b.contains("go=1") {
                            let _ = req.respond(
                                html(r#"<p>ok</p><video><source src="/files/secret.mp4"></video>"#.into()).with_header(header("Set-Cookie", "ok=1; Path=/")),
                            );
                        } else {
                            let _ = req.respond(html(form.to_string()));
                        }
                    }
                    _ => {
                        let _ = req.respond(tiny_http::Response::from_string("nope").with_status_code(404));
                    }
                }
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

struct T {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    app: App,
}

fn options(base: &Path) -> AppOptions {
    let mut o = AppOptions::new(base.join("config"), Some(base.join("state")));
    o.scheduler = false;
    o.bt = BtConfig {
        dht: false,
        lsd: false,
        trackers: false,
        listen: Some("127.0.0.1:0".parse().unwrap()),
    };
    o
}

fn setup() -> T {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    fs::create_dir_all(base.join("cloud")).unwrap();
    fs::create_dir_all(base.join("config/rclone")).unwrap();
    fs::write(
        base.join("config/rclone/rclone.conf"),
        format!("[cloud]\ntype = alias\nremote = {}\n", base.join("cloud").display()),
    )
    .unwrap();
    let app = App::new(options(&base)).unwrap();
    T { _tmp: tmp, base, app }
}

impl T {
    fn call(&self, cmd: &str, a: Value) -> Value {
        self.app.call(cmd, a).unwrap_or_else(|e| panic!("{cmd} 失敗：{e:?}"))
    }

    fn tasks(&self) -> Vec<Value> {
        self.call("dl_list", json!({}))["tasks"].as_array().unwrap().clone()
    }

    fn task(&self, id: &str) -> Value {
        self.tasks().into_iter().find(|t| t["id"] == id).unwrap_or_else(|| panic!("沒有任務 {id}"))
    }

    /// 等到這些任務都結束（完成、失敗、取消）。
    fn wait(&self, ids: &[String]) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let ts: Vec<Value> = ids.iter().map(|i| self.task(i)).collect();
            if ts.iter().all(|t| ["done", "failed", "cancelled"].contains(&t["stage"].as_str().unwrap()) && t["job"].is_null()) {
                return ts;
            }
            assert!(Instant::now() < deadline, "任務沒有結束：{ts:#?}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn wait_stage(&self, id: &str, f: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let t = self.task(id);
            if f(&t) {
                return t;
            }
            assert!(Instant::now() < deadline, "沒有等到：{t:#}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn add(&self, a: Value) -> Vec<String> {
        let r = self.call("dl_add", a);
        r["added"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect()
    }
}

fn partial_dirs(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".mcm-partial-"))
        .collect()
}

fn files() -> HashMap<String, Vec<u8>> {
    let mut m = HashMap::new();
    m.insert("files/a.bin".into(), data(100_000, 1));
    m.insert("files/b.bin".into(), data(5_000, 2));
    m.insert("files/clip.mp4".into(), data(70_000, 3));
    m.insert("files/secret.mp4".into(), data(33_333, 4));
    m.insert("dispo".into(), data(12_345, 5));
    m.insert("slow.bin".into(), data(1_500_000, 6));
    m
}

#[test]
fn links_are_previewed_before_adding() {
    let t = setup();
    let dl = t.base.join("dl");
    let text = "https://example.com/a.zip\nhttps://pan.baidu.com/s/1Abc 提取碼: k9k9\nmagnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\nhttps://mypikpak.com/s/VN1\nhttps://example.com/blog\n\n隨便一行";
    let p = t.call("dl_preview", json!({"text": text, "dest": dl.to_string_lossy()}));
    let items = p["items"].as_array().unwrap();
    assert_eq!(items.len(), 5, "{p:#}");
    assert_eq!(items[0]["route"], "http");
    assert_eq!(items[1]["kind"], "baidu_share");
    assert_eq!(items[1]["password"], "k9k9");
    assert!(items[1]["problem"].as_str().unwrap().contains("百度"), "沒裝 BaiduPCS-Go 要提醒");
    assert_eq!(items[2]["route"], "bt");
    assert!(items[3]["problem"].is_string() && items[3]["route"].is_null());
    assert_eq!(items[4]["kind"], "page");
    assert_eq!(p["dest_text"], dl.to_string_lossy().as_ref());
    // 目的地要是完整路徑
    let e = t.app.call("dl_preview", json!({"text": text, "dest": "相對/路徑"})).unwrap_err();
    assert_eq!(e.code, "bad_args");
    // 存到百度：只有走百度的路線可以
    let b = t.call("dl_preview", json!({"text": "https://example.com/a.zip\nhttps://youtu.be/x", "baidu": "我的/資料"}));
    assert_eq!(b["dest_text"], "百度網盤:/我的/資料");
    assert_eq!(b["items"][0]["route"], "baidu_offline");
    assert!(b["items"][1]["problem"].is_string());
    // 加入時有問題的不加，其他照加
    let r = t.call("dl_add", json!({"text": "https://mypikpak.com/s/VN1", "dest": dl.to_string_lossy()}));
    assert_eq!(r["added"].as_array().unwrap().len(), 0);
    assert_eq!(r["skipped"].as_array().unwrap().len(), 1);
}

#[test]
fn files_pages_and_password_pages_land_in_a_local_folder() {
    let t = setup();
    let web = site(files());
    let dl = t.base.join("下載");
    fs::create_dir_all(&dl).unwrap();
    fs::write(dl.join("a.bin"), b"old").unwrap();
    let text = format!("{web}/files/a.bin\n{web}/dispo\n{web}/page\n{web}/locked\n{web}/files/missing.bin");
    let ids = t.add(json!({"text": text, "dest": dl.to_string_lossy(), "password": "right"}));
    assert_eq!(ids.len(), 5);
    let ts = t.wait(&ids);
    for x in &ts[..4] {
        assert_eq!(x["stage"], "done", "{x:#}");
    }
    assert_eq!(ts[4]["stage"], "failed");
    assert!(ts[4]["message"].as_str().unwrap().contains("404"), "{:#}", ts[4]);
    // 同名不覆蓋
    assert_eq!(fs::read(dl.join("a.bin")).unwrap(), b"old");
    assert_eq!(fs::read(dl.join("a (2).bin")).unwrap(), data(100_000, 1));
    assert_eq!(ts[0]["files"][0], dl.join("a (2).bin").to_string_lossy().as_ref());
    // Content-Disposition 的中文檔名
    assert_eq!(fs::read(dl.join("報告.pdf")).unwrap(), data(12_345, 5));
    // 網頁裡的影片、要密碼的網頁
    assert_eq!(fs::read(dl.join("clip.mp4")).unwrap(), data(70_000, 3));
    assert_eq!(fs::read(dl.join("secret.mp4")).unwrap(), data(33_333, 4));
    // 做完的工作資料夾都收掉了；失敗的那個留著（重試時接著用）
    let left = partial_dirs(&dl);
    assert_eq!(left, vec![format!(".mcm-partial-{}", ids[4])], "{left:?}");
    // 移除失敗的任務：工作資料夾一起清掉，你的檔案不動
    t.call("dl_remove", json!({"ids": [ids[4].clone()]}));
    assert!(partial_dirs(&dl).is_empty());
    assert!(dl.join("a.bin").exists());
    // 密碼錯
    let bad = t.add(json!({"text": format!("{web}/locked"), "dest": dl.to_string_lossy(), "password": "wrong"}));
    let b = t.wait(&bad);
    assert_eq!(b[0]["stage"], "failed");
    assert!(b[0]["message"].as_str().unwrap().contains("密碼"), "{:#}", b[0]);
    // 沒給密碼
    let none = t.add(json!({"text": format!("{web}/locked"), "dest": dl.to_string_lossy()}));
    let n = t.wait(&none);
    assert!(n[0]["message"].as_str().unwrap().contains("要密碼"), "{:#}", n[0]);
    // 完成的從清單清掉，不動檔案
    t.call("dl_clear_done", json!({}));
    assert!(t.tasks().iter().all(|x| x["stage"] != "done"));
    assert!(dl.join("clip.mp4").exists());
}

#[test]
fn cancel_then_retry_resumes_and_restart_continues() {
    let t = setup();
    let web = site(files());
    let dl = t.base.join("dl");
    let ids = t.add(json!({"text": format!("{web}/slow.bin"), "dest": dl.to_string_lossy()}));
    let id = ids[0].clone();
    let x = t.wait_stage(&id, |x| x["stage"] == "downloading" && x["job"].is_u64());
    let job = x["job"].as_u64().unwrap();
    // 等它下載了一些
    let deadline = Instant::now() + Duration::from_secs(10);
    while t.app.jobs().get(job).map(|v| v.bytes_done).unwrap_or(0) < 200_000 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    t.call("dl_cancel", json!({"id": id}));
    let c = t.wait(&ids);
    assert_eq!(c[0]["stage"], "cancelled");
    let part = dl.join(format!(".mcm-partial-{id}")).join(".download.part");
    let had = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    assert!(had >= 200_000, "取消後下載到一半的部分要留著：{had}");
    // 重試：接著下載（不是從頭）
    t.call("dl_retry", json!({"id": id}));
    let r = t.wait(&ids);
    assert_eq!(r[0]["stage"], "done", "{:#}", r[0]);
    assert_eq!(fs::read(dl.join("slow.bin")).unwrap(), data(1_500_000, 6));
    assert!(partial_dirs(&dl).is_empty());

    // 下載到一半關掉程式：下次開啟接著做
    let ids2 = t.add(json!({"text": format!("{web}/slow.bin"), "dest": dl.to_string_lossy()}));
    let id2 = ids2[0].clone();
    let x = t.wait_stage(&id2, |x| x["stage"] == "downloading" && x["job"].is_u64());
    let job = x["job"].as_u64().unwrap();
    while t.app.jobs().get(job).map(|v| v.bytes_done).unwrap_or(0) < 100_000 {
        std::thread::sleep(Duration::from_millis(10));
    }
    t.app.shutdown(Duration::from_secs(5));
    let saved: Value = serde_json::from_slice(&fs::read(t.base.join("config/downloads.json")).unwrap()).unwrap();
    let rec = saved.as_array().unwrap().iter().find(|v| v["id"] == id2.as_str()).unwrap().clone();
    assert_eq!(rec["stage"], "queued", "結束程式不算取消：{rec:#}");
    let app2 = App::new(options(&t.base)).unwrap();
    let t2 = T { _tmp: tempfile::tempdir().unwrap(), base: t.base.clone(), app: app2 };
    let r = t2.wait(&ids2);
    assert_eq!(r[0]["stage"], "done", "{:#}", r[0]);
    assert_eq!(fs::read(dl.join("slow (2).bin")).unwrap(), data(1_500_000, 6));
    t2.app.shutdown(Duration::from_secs(2));
}

#[test]
fn downloads_go_to_a_cloud_account_through_a_kept_cache() {
    if !have_rclone() {
        eprintln!("沒有 rclone，跳過");
        return;
    }
    let t = setup();
    let web = site(files());
    fs::create_dir_all(t.base.join("cloud/in")).unwrap();
    fs::write(t.base.join("cloud/in/a.bin"), b"old").unwrap();
    let ids = t.add(json!({"text": format!("{web}/files/a.bin\n{web}/page"), "dest": "cloud:in"}));
    let ts = t.wait(&ids);
    for x in &ts {
        assert_eq!(x["stage"], "done", "{x:#}");
        assert_eq!(x["stages"], json!(["queued", "resolving", "downloading", "uploading", "verifying", "done"]));
    }
    assert_eq!(fs::read(t.base.join("cloud/in/a.bin")).unwrap(), b"old");
    assert_eq!(fs::read(t.base.join("cloud/in/a (2).bin")).unwrap(), data(100_000, 1));
    assert_eq!(fs::read(t.base.join("cloud/in/clip.mp4")).unwrap(), data(70_000, 3));
    assert_eq!(ts[0]["files"][0], "cloud:in/a (2).bin");
    // 暫存保留（預設 7 天）
    let cache = t.base.join("config/download-cache").join(ids[0].as_str());
    assert!(cache.join("a.bin").is_file(), "暫存要留著");
    assert!(ts[0]["cache"].is_string());
    // 保留 0 小時：驗證完就清掉
    t.call("settings_set", json!({"patch": {"dl_cache_hours": 0}}));
    let more = t.add(json!({"text": format!("{web}/files/b.bin"), "dest": "cloud:in/sub"}));
    let m = t.wait(&more);
    assert_eq!(m[0]["stage"], "done", "{:#}", m[0]);
    assert_eq!(fs::read(t.base.join("cloud/in/sub/b.bin")).unwrap(), data(5_000, 2));
    assert!(m[0]["cache"].is_null());
    assert!(!t.base.join("config/download-cache").join(more[0].as_str()).exists());
    // 到期清理：之前那個也照新的保留時間清掉
    t.app.tick(mcm_app::settings::now_secs() + 3600);
    assert!(!cache.exists());
    assert!(t.task(&ids[0])["cache"].is_null());
    // 雲端的檔案不受影響
    assert!(t.base.join("cloud/in/a (2).bin").is_file());
}

/// 本機做種（BT）。
fn seed(dir: &Path, path: &Path) -> (tokio::runtime::Runtime, Arc<Session>, String, std::net::SocketAddr) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let session = rt
        .block_on(Session::new_with_opts(
            dir.to_path_buf(),
            SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                ipv4_only: true,
                listen: Some(ListenerOptions {
                    listen_addr: "127.0.0.1:0".parse().unwrap(),
                    ipv4_only: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ))
        .unwrap();
    let spawner = rt.block_on(async { BlockingSpawner::new(2) });
    let created = rt
        .block_on(create_torrent(path, CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(32 * 1024) }, &spawner))
        .unwrap();
    let hash = created.info_hash().as_string();
    let bytes = created.as_bytes().unwrap();
    let out = created.output_folder.to_string_lossy().into_owned();
    let s = session.clone();
    let h = rt
        .block_on(async move {
            s.add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(AddTorrentOptions { overwrite: true, output_folder: Some(out), disable_trackers: true, ..Default::default() }),
            )
            .await
        })
        .unwrap()
        .into_handle()
        .unwrap();
    for _ in 0..200 {
        if h.stats().finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let addr = session.listen_addr().unwrap();
    (rt, session, hash, addr)
}

#[test]
fn magnet_links_download_with_bt_into_the_folder() {
    let t = setup();
    let src = t.base.join("src/合集");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.bin"), data(150_000, 7)).unwrap();
    fs::write(src.join("sub/b.txt"), b"bt").unwrap();
    let (_rt, _s, hash, addr) = seed(&t.base.join("seed"), &src);
    let dl = t.base.join("dl");
    fs::create_dir_all(dl.join("合集")).unwrap();
    let magnet = format!("magnet:?xt=urn:btih:{hash}&dn=x&x.pe={addr}");
    let ids = t.add(json!({"text": magnet, "dest": dl.to_string_lossy()}));
    let ts = t.wait(&ids);
    assert_eq!(ts[0]["stage"], "done", "{:#}", ts[0]);
    assert_eq!(ts[0]["title"], "合集");
    // 已經有同名資料夾：另外放一個，不混進去
    assert_eq!(fs::read(dl.join("合集 (2)/a.bin")).unwrap(), data(150_000, 7));
    assert_eq!(fs::read(dl.join("合集 (2)/sub/b.txt")).unwrap(), b"bt");
    assert!(partial_dirs(&dl).is_empty());
    t.app.shutdown(Duration::from_secs(2));
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// 假的 GitHub：發行頁資料＋檔案。`bad` 裡的工具給錯的核對值。
fn fake_github(assets: Vec<(&'static str, &'static str, String, Vec<u8>, bool)>) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let b2 = base.clone();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let url = req.url().to_string();
            let resp = if let Some(rest) = url.strip_prefix("/repos/") {
                let repo = rest.trim_end_matches("/releases/latest");
                let list: Vec<Value> = assets
                    .iter()
                    .filter(|a| a.0 == repo)
                    .map(|(_, name, _, body, bad)| {
                        let d = if *bad { "0".repeat(64) } else { sha256_hex(body) };
                        json!({"name": name, "browser_download_url": format!("{b2}/dl/{name}"), "digest": format!("sha256:{d}")})
                    })
                    .collect();
                let tag = assets.iter().find(|a| a.0 == repo).map(|a| a.2.clone()).unwrap_or_default();
                tiny_http::Response::from_string(json!({"tag_name": tag, "assets": list}).to_string())
            } else if let Some(name) = url.strip_prefix("/dl/") {
                match assets.iter().find(|a| a.1 == name) {
                    Some(a) => tiny_http::Response::from_data(a.3.clone()),
                    None => tiny_http::Response::from_string("nope").with_status_code(404),
                }
            } else {
                tiny_http::Response::from_string("nope").with_status_code(404)
            };
            let _ = req.respond(resp);
        }
    });
    base
}

#[cfg(target_os = "linux")]
#[test]
fn tools_install_from_checked_releases_only() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    // deno：zip 裡的執行檔
    let mut zbuf = std::io::Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut zbuf);
        z.start_file("deno", zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(b"#!/bin/sh\necho 'deno 9.9.9'\n").unwrap();
        z.finish().unwrap();
    }
    let site = fake_github(vec![
        ("yt-dlp/yt-dlp", "yt-dlp_linux", "2026.11.01".into(), b"#!/bin/sh\necho 2026.11.01\n".to_vec(), false),
        ("denoland/deno", "deno-x86_64-unknown-linux-gnu.zip", "v9.9.9".into(), zbuf.into_inner(), false),
        ("qjfoidnh/BaiduPCS-Go", "BaiduPCS-Go-v4.0.2-linux-amd64.zip", "v4.0.2".into(), b"not checked".to_vec(), true),
    ]);
    let mut o = options(&base);
    o.tools_api_base = site;
    o.rclone_search_path = false;
    let app = App::new(o).unwrap();
    let t = T { _tmp: tmp, base: base.clone(), app };
    let st = t.call("tools", json!({}));
    assert!(st["tools"].as_array().unwrap().iter().all(|x| x["found"] == false), "{st:#}");
    let run = |id: &str| {
        let job = t.call("tool_install", json!({"id": id}))["id"].as_u64().unwrap();
        serde_json::to_value(t.app.jobs().wait(job, Duration::from_secs(30)).unwrap()).unwrap()
    };
    let v = run("yt-dlp");
    assert_eq!(v["state"], "done", "{v:#}");
    let v = run("deno");
    assert_eq!(v["state"], "done", "{v:#}");
    let v = run("baidupcs");
    assert_eq!(v["state"], "failed");
    assert!(v["message"].as_str().unwrap_or("").contains("核對不符"), "{v:#}");
    let st = t.call("tools", json!({}));
    let get = |id: &str| st["tools"].as_array().unwrap().iter().find(|x| x["id"] == id).unwrap().clone();
    assert_eq!(get("yt-dlp")["found"], true);
    assert_eq!(get("yt-dlp")["managed"], true);
    assert_eq!(get("yt-dlp")["version"], "2026.11.01");
    assert_eq!(get("deno")["version"], "deno 9.9.9");
    assert_eq!(get("baidupcs")["found"], false, "核對不符的不能放進去");
    assert!(base.join("config/tools/yt-dlp").is_file());
    // 沒有裝 BaiduPCS-Go：登入百度要先裝
    assert_eq!(t.app.call("baidu_login", json!({"bduss": "x"})).unwrap_err().code, "no_tool");
    assert_eq!(t.call("baidu_status", json!({}))["installed"], false);
    assert_eq!(t.app.call("tool_install", json!({"id": "nope"})).unwrap_err().code, "bad_args");
}
