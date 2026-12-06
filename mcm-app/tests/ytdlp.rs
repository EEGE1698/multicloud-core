//! yt-dlp：用真的 yt-dlp（環境變數 `MCM_TEST_YTDLP` 指到執行檔；沒有就跳過）從本機的假網站下載，
//! 核對進度、找出下載好的檔案、暫停（停掉再重新啟動接著下載）。

use mcm_app::events::EventBus;
use mcm_app::jobs::{JobManager, JobMeta, JobState};
use mcm_app::tools::Tools;
use mcm_app::ytdlp::{self, MediaOptions};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn ytdlp() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("MCM_TEST_YTDLP")?);
    p.is_file().then_some(p)
}

fn data(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(7).wrapping_add(3)).collect()
}

struct Slow(std::io::Cursor<Vec<u8>>);

impl Read for Slow {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        std::thread::sleep(Duration::from_millis(20));
        let n = buf.len().min(16 * 1024);
        self.0.read(&mut buf[..n])
    }
}

fn site() -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            std::thread::spawn(move || {
                let body = data(1_200_000);
                let start = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Range"))
                    .and_then(|h| h.value.as_str().strip_prefix("bytes=").and_then(|v| v.split('-').next()).and_then(|v| v.parse::<usize>().ok()));
                let s = start.unwrap_or(0).min(body.len());
                let part = body[s..].to_vec();
                let len = part.len();
                let mut headers = vec![
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"video/mp4"[..]).unwrap(),
                    tiny_http::Header::from_bytes(&b"Accept-Ranges"[..], &b"bytes"[..]).unwrap(),
                ];
                let code = if start.is_some() {
                    headers.push(tiny_http::Header::from_bytes(&b"Content-Range"[..], format!("bytes {s}-{}/{}", body.len() - 1, body.len()).as_bytes()).unwrap());
                    206
                } else {
                    200
                };
                let slow = req.url().contains("slow");
                let reader: Box<dyn Read + Send> = if slow { Box::new(Slow(std::io::Cursor::new(part))) } else { Box::new(std::io::Cursor::new(part)) };
                let _ = req.respond(tiny_http::Response::new(tiny_http::StatusCode(code), headers, reader, Some(len), None));
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn tools_with(exe: &std::path::Path, dir: &std::path::Path) -> Tools {
    std::fs::create_dir_all(dir).unwrap();
    let w = dir.join("yt-dlp");
    std::fs::write(&w, format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", exe.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&w, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Tools::new(dir.to_path_buf(), false, "http://127.0.0.1:1".into())
}

fn meta() -> JobMeta {
    JobMeta { kind: "download".into(), title: "yt".into(), from: None, to: None, items: 1, retryable: false }
}

#[test]
fn ytdlp_downloads_reports_progress_and_survives_pause() {
    let Some(exe) = ytdlp() else {
        eprintln!("沒有 MCM_TEST_YTDLP，跳過");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let tools = Arc::new(tools_with(&exe, &tmp.path().join("tools")));
    let web = site();
    let jobs = JobManager::new(EventBus::new(), 2);

    // 1) 一般下載：檔名用標題＋代號，進度數字對得上
    let out = tmp.path().join("w1");
    let (t, o, u) = (tools.clone(), out.clone(), format!("{web}/v/clip.mp4"));
    let id = jobs.submit(meta(), Box::new(move |ctx| {
        let r = ytdlp::run(&t, ctx, &u, &o, &MediaOptions::default(), 0)?;
        Ok(Some(serde_json::json!({ "files": r.files.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(), "title": r.title })))
    }));
    let v = jobs.wait(id, Duration::from_secs(120)).unwrap();
    assert_eq!(v.state, JobState::Done, "{:?} {:?}", v.message, v.errors);
    let files: Vec<String> = serde_json::from_value(v.result.as_ref().unwrap()["files"].clone()).unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].ends_with("clip [clip].mp4"), "{files:?}");
    assert_eq!(std::fs::read(&files[0]).unwrap(), data(1_200_000));
    assert_eq!(v.bytes_done, 1_200_000);

    // 2) 暫停：yt-dlp 停掉；繼續：重新啟動，從 .part 接著下載
    let out = tmp.path().join("w2");
    let (t, o, u) = (tools.clone(), out.clone(), format!("{web}/v/slow.mp4"));
    let id = jobs.submit(meta(), Box::new(move |ctx| {
        let r = ytdlp::run(&t, ctx, &u, &o, &MediaOptions::default(), 0)?;
        Ok(Some(serde_json::json!({ "files": r.files.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>() })))
    }));
    let deadline = Instant::now() + Duration::from_secs(60);
    while jobs.get(id).unwrap().bytes_done < 200_000 {
        assert!(Instant::now() < deadline, "沒有開始下載：{:?}", jobs.get(id));
        std::thread::sleep(Duration::from_millis(20));
    }
    jobs.pause(id);
    let deadline = Instant::now() + Duration::from_secs(20);
    while jobs.get(id).unwrap().state != JobState::Paused {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let parts: Vec<_> = std::fs::read_dir(&out).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(parts.iter().any(|n| n.ends_with(".part")), "暫停時下載到一半的檔案要留著：{parts:?}");
    let paused_bytes = jobs.get(id).unwrap().bytes_done;
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(jobs.get(id).unwrap().bytes_done, paused_bytes, "暫停中不該再下載");
    jobs.resume(id);
    let v = jobs.wait(id, Duration::from_secs(120)).unwrap();
    assert_eq!(v.state, JobState::Done, "{:?} {:?}", v.message, v.errors);
    let files: Vec<String> = serde_json::from_value(v.result.as_ref().unwrap()["files"].clone()).unwrap();
    assert_eq!(std::fs::read(&files[0]).unwrap(), data(1_200_000));

    // 3) 不支援的網址：錯誤講人話
    let (t, o) = (tools.clone(), tmp.path().join("w3"));
    let id = jobs.submit(meta(), Box::new(move |ctx| {
        ytdlp::run(&t, ctx, "http://127.0.0.1:1/nothing", &o, &MediaOptions::default(), 0)?;
        Ok(None)
    }));
    let v = jobs.wait(id, Duration::from_secs(120)).unwrap();
    assert_eq!(v.state, JobState::Failed);
}
