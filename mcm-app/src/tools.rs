//! 外部工具：yt-dlp（影音）、FFmpeg（合併、轉檔）、Deno（yt-dlp 解 YouTube 需要）、BaiduPCS-Go（百度轉存、離線下載）。
//! rclone 另外在 `rclone.rs`。
//!
//! 找得到就用（程式資料夾 → 程式旁邊 → PATH）。找不到可以從各自的官方 GitHub 發行頁下載最新版：
//! 核對 GitHub 對那個檔案給的 SHA-256（或發行頁附的核對清單）才用，對不上就不用。

use crate::fsops::{unique_suffix, PARTIAL_PREFIX};
use serde::Serialize;
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub struct ToolSpec {
    pub id: &'static str,
    pub label: &'static str,
    /// 執行檔的名字（不含 .exe）。
    pub exe: &'static str,
    /// 同一個壓縮檔裡另外要放出來的執行檔（FFmpeg 的 ffprobe）。
    pub extra: &'static [&'static str],
    /// GitHub 的 owner/repo。
    pub repo: &'static str,
    /// 這台電腦要下載哪一個檔案（發行頁的檔名條件）。
    pub asset: fn(&str) -> bool,
    pub version_args: &'static [&'static str],
    pub purpose: &'static str,
}

fn win() -> bool {
    cfg!(windows)
}

fn arm() -> bool {
    std::env::consts::ARCH == "aarch64"
}

fn asset_ytdlp(n: &str) -> bool {
    if win() {
        n == if arm() { "yt-dlp_arm64.exe" } else { "yt-dlp.exe" }
    } else {
        n == if arm() { "yt-dlp_linux_aarch64" } else { "yt-dlp_linux" }
    }
}

fn asset_ffmpeg(n: &str) -> bool {
    let plat = if win() { if arm() { "winarm64" } else { "win64" } } else if arm() { "linuxarm64" } else { "linux64" };
    n.starts_with("ffmpeg-master-latest-") && n.contains(&format!("-{plat}-gpl")) && !n.contains("shared") && n.ends_with(".zip")
}

fn asset_deno(n: &str) -> bool {
    let triple = match (win(), arm()) {
        (true, false) => "x86_64-pc-windows-msvc",
        (true, true) => "aarch64-pc-windows-msvc",
        (false, false) => "x86_64-unknown-linux-gnu",
        (false, true) => "aarch64-unknown-linux-gnu",
    };
    n == format!("deno-{triple}.zip")
}

fn asset_baidupcs(n: &str) -> bool {
    let plat = match (win(), arm()) {
        (true, false) => "windows-x64",
        (true, true) => "windows-arm64",
        (false, false) => "linux-amd64",
        (false, true) => "linux-arm64",
    };
    n.starts_with("BaiduPCS-Go-") && n.ends_with(&format!("-{plat}.zip"))
}

pub const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        id: "yt-dlp",
        label: "yt-dlp",
        exe: "yt-dlp",
        extra: &[],
        repo: "yt-dlp/yt-dlp",
        asset: asset_ytdlp,
        version_args: &["--version"],
        purpose: "影音網站下載（YouTube 等）",
    },
    ToolSpec {
        id: "ffmpeg",
        label: "FFmpeg",
        exe: "ffmpeg",
        extra: &["ffprobe"],
        repo: "BtbN/FFmpeg-Builds",
        asset: asset_ffmpeg,
        version_args: &["-version"],
        purpose: "合併影音、轉成 MP3、寫入封面",
    },
    ToolSpec {
        id: "deno",
        label: "Deno",
        exe: "deno",
        extra: &[],
        repo: "denoland/deno",
        asset: asset_deno,
        version_args: &["--version"],
        purpose: "yt-dlp 解 YouTube 的 JavaScript 用（沒有它 YouTube 常常抓不到）",
    },
    ToolSpec {
        id: "baidupcs",
        label: "BaiduPCS-Go",
        exe: "BaiduPCS-Go",
        extra: &[],
        repo: "qjfoidnh/BaiduPCS-Go",
        asset: asset_baidupcs,
        version_args: &["--version"],
        purpose: "百度分享連結自動轉存、百度離線下載",
    },
];

pub fn spec(id: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|t| t.id == id)
}

fn exe_file(base: &str) -> String {
    if win() {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct ToolStatus {
    pub id: String,
    pub label: String,
    pub purpose: String,
    pub found: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    /// 是程式自己下載、放在程式資料夾的（可以按「更新」換新版）。
    pub managed: bool,
}

pub struct Tools {
    dir: PathBuf,
    search_path: bool,
    api_base: String,
    versions: Mutex<std::collections::HashMap<String, (PathBuf, String)>>,
}

impl Tools {
    /// `api_base`＝GitHub API 的位址（測試時換成本機的假站）。
    pub fn new(dir: PathBuf, search_path: bool, api_base: String) -> Tools {
        Tools {
            dir,
            search_path,
            api_base,
            versions: Mutex::new(Default::default()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 某個工具的執行檔在哪裡。
    pub fn find(&self, id: &str) -> Option<PathBuf> {
        let s = spec(id)?;
        let name = exe_file(s.exe);
        let mut cands = vec![self.dir.join(&name)];
        if self.search_path {
            if let Ok(me) = std::env::current_exe() {
                if let Some(d) = me.parent() {
                    cands.push(d.join(&name));
                }
            }
            if let Some(paths) = std::env::var_os("PATH") {
                for d in std::env::split_paths(&paths) {
                    cands.push(d.join(&name));
                }
            }
        }
        cands.into_iter().find(|p| p.is_file())
    }

    /// 版本（第一行輸出）；同一個檔案只問一次。
    pub fn version(&self, id: &str) -> Option<String> {
        let path = self.find(id)?;
        if let Some((p, v)) = self.versions.lock().unwrap_or_else(|e| e.into_inner()).get(id) {
            if *p == path {
                return Some(v.clone());
            }
        }
        let s = spec(id)?;
        let mut cmd = Command::new(&path);
        cmd.args(s.version_args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        crate::rclone::hide_window(&mut cmd);
        let out = run_with_timeout(cmd, Duration::from_secs(20))?;
        let v = out.lines().map(str::trim).find(|l| !l.is_empty())?.chars().take(120).collect::<String>();
        self.versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), (path, v.clone()));
        Some(v)
    }

    pub fn status(&self) -> Vec<ToolStatus> {
        TOOLS
            .iter()
            .map(|s| {
                let p = self.find(s.id);
                ToolStatus {
                    id: s.id.into(),
                    label: s.label.into(),
                    purpose: s.purpose.into(),
                    found: p.is_some(),
                    managed: p.as_ref().map(|p| p.starts_with(&self.dir)).unwrap_or(false),
                    version: p.as_ref().and_then(|_| self.version(s.id)),
                    path: p.map(|p| crate::loc::display(&p)),
                }
            })
            .collect()
    }

    /// 從官方 GitHub 發行頁下載最新版，核對 SHA-256 後放進程式資料夾。回傳（版本標籤，執行檔）。
    pub fn install(&self, id: &str, progress: &mut dyn FnMut(u64, Option<u64>), cancel: &dyn Fn() -> bool) -> Result<(String, PathBuf), String> {
        let s = spec(id).ok_or_else(|| format!("不認得的工具：{id}"))?;
        let agent = agent_for(&self.api_base);
        let url = format!("{}/repos/{}/releases/latest", self.api_base.trim_end_matches('/'), s.repo);
        let rel: Value = agent
            .get(&url)
            .set("Accept", "application/vnd.github+json")
            .call()
            .map_err(|e| format!("查不到 {} 的最新版：{e}", s.label))?
            .into_json()
            .map_err(|e| format!("GitHub 回的資料看不懂：{e}"))?;
        let tag = rel["tag_name"].as_str().unwrap_or("").to_string();
        let assets = rel["assets"].as_array().cloned().unwrap_or_default();
        let asset = assets
            .iter()
            .find(|a| a["name"].as_str().map(|n| (s.asset)(n)).unwrap_or(false))
            .ok_or_else(|| format!("{} {tag} 的發行頁沒有這台電腦能用的檔案", s.label))?;
        let name = asset["name"].as_str().unwrap_or("").to_string();
        let dl = asset["browser_download_url"].as_str().ok_or("發行頁沒有下載網址")?.to_string();
        let want = expected_sha256(&agent, asset, &assets, &name)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| crate::error::io_text(&e))?;
        let tmp = self.dir.join(format!("{PARTIAL_PREFIX}{}", unique_suffix()));
        let result = (|| -> Result<PathBuf, String> {
            let have = fetch_to(&agent, &dl, &tmp, progress, cancel)?;
            if have != want {
                return Err(format!("下載的 {name} 核對不符（SHA-256 應為 {want}，實際 {have}），沒有使用"));
            }
            let mut wanted: Vec<&str> = vec![s.exe];
            wanted.extend(s.extra.iter().copied());
            let mut placed = Vec::new();
            if name.ends_with(".zip") {
                let f = std::fs::File::open(&tmp).map_err(|e| crate::error::io_text(&e))?;
                let mut zip = zip::ZipArchive::new(f).map_err(|e| format!("壓縮檔打不開：{e}"))?;
                for base in &wanted {
                    let file = exe_file(base);
                    let idx = (0..zip.len())
                        .find(|i| {
                            zip.by_index(*i)
                                .map(|e| e.name().rsplit('/').next() == Some(file.as_str()) && !e.is_dir())
                                .unwrap_or(false)
                        })
                        .ok_or_else(|| format!("壓縮檔裡沒有 {file}"))?;
                    let mut ent = zip.by_index(idx).map_err(|e| e.to_string())?;
                    let part = self.dir.join(format!("{PARTIAL_PREFIX}{}", unique_suffix()));
                    let mut o = std::fs::File::create(&part).map_err(|e| crate::error::io_text(&e))?;
                    std::io::copy(&mut ent, &mut o).map_err(|e| format!("解壓縮失敗：{e}"))?;
                    o.sync_all().map_err(|e| crate::error::io_text(&e))?;
                    placed.push((part, file));
                }
            } else {
                // 單一執行檔（yt-dlp）
                let part = self.dir.join(format!("{PARTIAL_PREFIX}{}", unique_suffix()));
                std::fs::copy(&tmp, &part).map_err(|e| crate::error::io_text(&e))?;
                placed.push((part, exe_file(s.exe)));
            }
            let mut main = None;
            for (part, file) in placed {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755));
                }
                let dest = self.dir.join(&file);
                if dest.exists() {
                    // 舊版留一份（程式自己下載的工具；再舊的換掉）。
                    let old = self.dir.join(format!("{file}.old"));
                    let _ = std::fs::remove_file(&old);
                    std::fs::rename(&dest, &old).map_err(|e| format!("舊版 {file} 移不開（還在執行嗎？）：{}", crate::error::io_text(&e)))?;
                }
                std::fs::rename(&part, &dest).map_err(|e| crate::error::io_text(&e))?;
                if file == exe_file(s.exe) {
                    main = Some(dest);
                }
            }
            main.ok_or_else(|| "沒有放好執行檔".to_string())
        })();
        let _ = std::fs::remove_file(&tmp);
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with(PARTIAL_PREFIX) {
                let _ = std::fs::remove_file(e.path());
            }
        }
        self.versions.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        result.map(|p| (tag, p))
    }
}

fn agent_for(base: &str) -> ureq::Agent {
    let local = ["http://127.0.0.1", "http://localhost", "http://[::1]"].iter().any(|p| base.starts_with(p));
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .try_proxy_from_env(!local)
        .user_agent("mcm (multi-cloud file manager)")
        .build()
}

/// GitHub 對檔案給的 SHA-256（`digest: "sha256:…"`）；沒有的話找發行頁附的核對清單。都沒有就不下載。
fn expected_sha256(agent: &ureq::Agent, asset: &Value, assets: &[Value], name: &str) -> Result<String, String> {
    if let Some(d) = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")) {
        if d.len() == 64 && d.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(d.to_lowercase());
        }
    }
    for a in assets {
        let n = a["name"].as_str().unwrap_or("").to_lowercase();
        let is_sums = n.contains("sha256") || n.contains("sha2-256") || n == format!("{}.sha256sum", name.to_lowercase());
        if !is_sums {
            continue;
        }
        let Some(url) = a["browser_download_url"].as_str() else { continue };
        let Ok(r) = agent.get(url).call() else { continue };
        let mut text = String::new();
        if r.into_reader().take(1 << 20).read_to_string(&mut text).is_err() {
            continue;
        }
        if let Some(h) = crate::rclone::sum_for(&text, name) {
            return Ok(h);
        }
        // 單一檔案的 .sha256sum：只有雜湊（或「雜湊 檔名」）
        let first = text.split_whitespace().next().unwrap_or("");
        if n.ends_with(".sha256sum") && first.len() == 64 && first.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(first.to_lowercase());
        }
    }
    Err(format!("GitHub 沒有提供 {name} 的核對值，為了安全沒有下載"))
}

/// 下載到檔案，回傳 SHA-256（小寫十六進位）。
fn fetch_to(agent: &ureq::Agent, url: &str, to: &Path, progress: &mut dyn FnMut(u64, Option<u64>), cancel: &dyn Fn() -> bool) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let r = agent.get(url).call().map_err(|e| format!("下載失敗：{e}"))?;
    let total = r.header("Content-Length").and_then(|v| v.parse::<u64>().ok());
    let mut reader = r.into_reader().take(2 * 1024 * 1024 * 1024);
    let mut out = std::fs::File::create(to).map_err(|e| crate::error::io_text(&e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    loop {
        if cancel() {
            return Err("已取消".into());
        }
        let n = reader.read(&mut buf).map_err(|e| format!("下載中斷：{e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|e| crate::error::io_text(&e))?;
        got += n as u64;
        progress(got, total);
    }
    out.sync_all().map_err(|e| crate::error::io_text(&e))?;
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 跑一個指令，最多等 `timeout`，回傳標準輸出＋標準錯誤。
pub fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Option<String> {
    let mut child = cmd.spawn().ok()?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    }
    let mut s = String::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut s);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut s);
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_matches_its_own_release_names() {
        // 照這台電腦的平台挑檔案；只確定挑得出來、不會挑錯成別人的。
        let names = [
            "yt-dlp.exe", "yt-dlp_linux", "yt-dlp_arm64.exe", "yt-dlp_linux_aarch64", "yt-dlp_macos",
            "ffmpeg-master-latest-win64-gpl.zip", "ffmpeg-master-latest-win64-gpl-shared.zip", "ffmpeg-master-latest-linux64-gpl.zip",
            "deno-x86_64-pc-windows-msvc.zip", "deno-x86_64-unknown-linux-gnu.zip",
            "BaiduPCS-Go-v4.0.2-windows-x64.zip", "BaiduPCS-Go-v4.0.2-linux-amd64.zip",
        ];
        for t in TOOLS {
            let hits: Vec<&str> = names.iter().copied().filter(|n| (t.asset)(n)).collect();
            assert_eq!(hits.len(), 1, "{}: {hits:?}", t.id);
        }
    }
}
