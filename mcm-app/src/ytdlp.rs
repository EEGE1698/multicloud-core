//! 影音網站下載：交給 yt-dlp（外部程式），這裡負責參數、進度、取消、找出下載好的檔案。
//!
//! - 影片：H.264 優先、最高 1080p、合併成 MP4（iPad 2 這類舊裝置也能播）；需要 FFmpeg 合併。
//! - 只要聲音：直接取 m4a（AAC，Apple 裝置免轉檔）；指定 MP3 才轉（要 FFmpeg）。
//! - 寫入標題、封面、章節（`--embed-metadata --embed-thumbnail --embed-chapters`）。
//! - 不覆蓋（`--no-overwrites`），檔案寫在工作資料夾，之後才放到目的地。
//! - 播放清單預設只抓那一支；選「整個清單」最多 200 支（`--playlist-end 200`）。
//! - 暫停＝停掉 yt-dlp，繼續時重新啟動，從下載到一半的 `.part` 接著抓。

use crate::jobs::JobCtx;
use crate::tools::Tools;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MediaMode {
    /// 影片 MP4（H.264 優先、≤1080p）。
    #[default]
    Video,
    /// 只要聲音，m4a（AAC）。
    AudioM4a,
    /// 只要聲音，MP3。
    AudioMp3,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MediaOptions {
    #[serde(default)]
    pub mode: MediaMode,
    /// 影片最高解析度（高度），預設 1080。
    #[serde(default = "default_height")]
    pub max_height: u32,
    /// 播放清單整個抓（最多 200 支）。
    #[serde(default)]
    pub playlist: bool,
}

fn default_height() -> u32 {
    1080
}

impl Default for MediaOptions {
    fn default() -> Self {
        MediaOptions {
            mode: MediaMode::Video,
            max_height: 1080,
            playlist: false,
        }
    }
}

/// yt-dlp 的參數（不含網址）。
pub fn args(opts: &MediaOptions, out_dir: &Path, ffmpeg: Option<&Path>, deno: Option<&Path>, rate: u64) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "--newline".into(),
        "--no-colors".into(),
        "--progress".into(),
        "--no-overwrites".into(),
        "--no-mtime".into(),
        "--progress-template".into(),
        "download:MCMPROG %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(info.format_id)s".into(),
        "--print".into(),
        "video:MCMTITLE %(title)s".into(),
        "--print".into(),
        "after_move:MCMFILE %(filepath)s".into(),
        "-o".into(),
        format!("{}/%(title).150B [%(id)s].%(ext)s", crate::loc::display(out_dir)),
        "-N".into(),
        "4".into(),
    ];
    if opts.playlist {
        a.extend(["--yes-playlist".into(), "--playlist-end".into(), "200".into()]);
    } else {
        a.push("--no-playlist".into());
    }
    // 寫入標題、章節、封面都要 FFmpeg；沒有的話 yt-dlp 會在下載完之後報錯，所以只在有的時候才要求。
    if let Some(f) = ffmpeg {
        a.push("--ffmpeg-location".into());
        a.push(crate::loc::display(f.parent().unwrap_or(f)));
        a.extend(["--embed-metadata".into(), "--embed-chapters".into(), "--embed-thumbnail".into()]);
    }
    if let Some(d) = deno {
        a.push("--js-runtimes".into());
        a.push(format!("deno:{}", crate::loc::display(d)));
    }
    if rate > 0 {
        a.push("--limit-rate".into());
        a.push(rate.to_string());
    }
    let h = opts.max_height.clamp(144, 4320);
    match opts.mode {
        MediaMode::Video if ffmpeg.is_some() => {
            a.push("-f".into());
            a.push(format!(
                "bv*[height<={h}][vcodec^=avc1]+ba[ext=m4a]/b[height<={h}][ext=mp4]/bv*[height<={h}]+ba/b[height<={h}]/b"
            ));
            a.push("--merge-output-format".into());
            a.push("mp4".into());
        }
        // 沒有 FFmpeg 不能合併影音：只挑本來就是單一檔案的（YouTube 這種通常最高 360p，裝了 FFmpeg 才有高畫質）。
        MediaMode::Video => {
            a.push("-f".into());
            a.push(format!("b[height<={h}][ext=mp4]/b[height<={h}]/b"));
        }
        MediaMode::AudioM4a => {
            a.extend(["-f".into(), "ba[ext=m4a]/ba".into()]);
            if ffmpeg.is_some() {
                a.extend(["-x".into(), "--audio-format".into(), "m4a".into()]);
            }
        }
        MediaMode::AudioMp3 => {
            a.extend(["-f".into(), "ba".into(), "-x".into(), "--audio-format".into(), "mp3".into(), "--audio-quality".into(), "0".into()]);
        }
    }
    a
}

/// 一行 yt-dlp 輸出。
#[derive(Debug, PartialEq)]
pub enum Line {
    /// （已下載，總大小）
    Progress(u64, Option<u64>, String),
    Title(String),
    File(PathBuf),
    Error(String),
    Other,
}

pub fn parse_line(l: &str) -> Line {
    let num = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64);
    if let Some(rest) = l.strip_prefix("MCMPROG ") {
        let p: Vec<&str> = rest.split_whitespace().collect();
        if p.len() >= 3 {
            let done = num(p[0]).unwrap_or(0);
            let total = num(p[1]).or_else(|| num(p[2]));
            return Line::Progress(done, total, p.get(3).unwrap_or(&"").to_string());
        }
        return Line::Other;
    }
    if let Some(t) = l.strip_prefix("MCMTITLE ") {
        return Line::Title(t.trim().to_string());
    }
    if let Some(f) = l.strip_prefix("MCMFILE ") {
        return Line::File(PathBuf::from(f.trim()));
    }
    if let Some(e) = l.strip_prefix("ERROR: ") {
        return Line::Error(e.trim().to_string());
    }
    Line::Other
}

/// 錯誤訊息換成看得懂的話。
fn explain(e: &str) -> String {
    let low = e.to_lowercase();
    let hint = if low.contains("sign in to confirm") || low.contains("login") || low.contains("members-only") || low.contains("private") {
        "（要登入或會員才能看的內容不處理）"
    } else if low.contains("unsupported url") {
        "（yt-dlp 不支援這個網站或網址）"
    } else if low.contains("ffmpeg") {
        "（需要 FFmpeg：到下載中心的「工具」安裝）"
    } else if low.contains("js") && low.contains("runtime") || low.contains("deno") {
        "（YouTube 需要 Deno：到下載中心的「工具」安裝）"
    } else if low.contains("http error 429") || low.contains("too many requests") {
        "（網站暫時拒絕：請求太頻繁，晚點再試）"
    } else if low.contains("already been downloaded") {
        "（目的地已經有這個檔案，沒有覆蓋）"
    } else {
        ""
    };
    format!("{e}{hint}")
}

pub struct Outcome {
    pub title: Option<String>,
    pub files: Vec<PathBuf>,
}

/// yt-dlp 還沒做完的暫存檔（不算下載結果）。
fn is_partial(name: &str) -> bool {
    let low = name.to_lowercase();
    low.ends_with(".part")
        || low.ends_with(".ytdl")
        || low.ends_with(".temp")
        || low.ends_with(".tmp")
        || low.contains(".part-frag")
        || low.contains(".temp.")
        || name.starts_with('.')
}

/// 工作資料夾裡已經完成的檔案（只看第一層）。
pub fn finished_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .filter(|e| !is_partial(&e.file_name().to_string_lossy()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

enum Stop {
    Exited(std::process::ExitStatus),
    Paused,
}

/// 跑 yt-dlp 下載到 `out_dir`（任務自己的工作資料夾）。
pub fn run(tools: &Tools, ctx: &JobCtx, url: &str, out_dir: &Path, opts: &MediaOptions, rate: u64) -> Result<Outcome, String> {
    let exe = tools
        .find("yt-dlp")
        .ok_or("找不到 yt-dlp：到下載中心的「工具」按「安裝」")?;
    let ffmpeg = tools.find("ffmpeg");
    if opts.mode == MediaMode::AudioMp3 && ffmpeg.is_none() {
        return Err("轉成 MP3 需要 FFmpeg：到下載中心的「工具」按「安裝」".into());
    }
    let deno = tools.find("deno");
    std::fs::create_dir_all(out_dir).map_err(|e| crate::error::io_text(&e))?;
    let mut title = None;
    let mut printed = Vec::new();
    let mut errors = Vec::new();
    let mut counted = 0u64;
    let status = loop {
        let mut cmd = Command::new(&exe);
        cmd.args(args(opts, out_dir, ffmpeg.as_deref(), deno.as_deref(), rate))
            .arg("--")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::rclone::hide_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("yt-dlp 啟動失敗：{e}"))?;
        let (tx, rx) = mpsc::channel::<String>();
        let pipes: [Option<Box<dyn std::io::Read + Send>>; 2] = [
            child.stdout.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
            child.stderr.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        ];
        for pipe in pipes.into_iter().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for l in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let _ = tx.send(l);
                }
            });
        }
        drop(tx);
        ctx.set_running();
        // 影片＋聲音是兩個檔案先後下載：每換一個，總量加上新的那個。
        let mut cur_fmt = String::new();
        let (mut base_done, mut base_total, mut last_done, mut last_total) = (0u64, 0u64, 0u64, 0u64);
        let stop = loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(l) => match parse_line(&l) {
                    Line::Progress(done, total, fmt) => {
                        if fmt != cur_fmt || done < last_done {
                            base_done += last_done;
                            base_total += last_total;
                            cur_fmt = fmt;
                        }
                        last_done = done;
                        last_total = total.unwrap_or(last_total).max(done);
                        ctx.set_totals(1, base_total + last_total);
                        let now = base_done + last_done;
                        if now > counted {
                            ctx.add_bytes(now - counted);
                            counted = now;
                        }
                    }
                    Line::Title(t) => {
                        ctx.set_message(&t);
                        title.get_or_insert(t);
                    }
                    Line::File(f) => printed.push(f),
                    Line::Error(e) => errors.push(explain(&e)),
                    Line::Other => {}
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Stop::Exited(child.wait().map_err(|e| e.to_string())?);
                }
            }
            if ctx.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                return Err("已取消".into());
            }
            if ctx.is_paused() {
                let _ = child.kill();
                let _ = child.wait();
                break Stop::Paused;
            }
        };
        match stop {
            Stop::Exited(st) => break st,
            Stop::Paused => {
                // 等你按繼續（或取消），再重新啟動 yt-dlp，從 .part 接著下載。
                if ctx.checkpoint().is_err() {
                    return Err("已取消".into());
                }
                errors.clear();
            }
        }
    };
    let mut files: Vec<PathBuf> = printed.into_iter().filter(|f| f.is_file()).collect();
    for f in finished_files(out_dir) {
        if !files.iter().any(|x| same_file(x, &f)) {
            files.push(f);
        }
    }
    if !status.success() && files.is_empty() {
        return Err(errors.pop().unwrap_or_else(|| "yt-dlp 失敗（沒有說明原因）".into()));
    }
    for e in errors {
        ctx.error(url, &e);
    }
    if files.is_empty() {
        return Err("yt-dlp 沒有下載任何檔案".into());
    }
    ctx.set_message("");
    Ok(Outcome { title, files })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_and_result_lines_are_understood() {
        assert_eq!(parse_line("MCMPROG 1024 30368 NA 18"), Line::Progress(1024, Some(30368), "18".into()));
        assert_eq!(parse_line("MCMPROG 2048 NA 50000.5 140"), Line::Progress(2048, Some(50000), "140".into()));
        assert_eq!(parse_line("MCMPROG NA NA NA x"), Line::Progress(0, None, "x".into()));
        assert_eq!(parse_line("MCMTITLE 我的影片"), Line::Title("我的影片".into()));
        assert_eq!(parse_line("MCMFILE /tmp/a [x].mp4"), Line::File(PathBuf::from("/tmp/a [x].mp4")));
        assert!(matches!(parse_line("ERROR: Unsupported URL: x"), Line::Error(_)));
        assert_eq!(parse_line("[download] something"), Line::Other);
    }

    #[test]
    fn arguments_follow_the_options() {
        let dir = Path::new("/w");
        let v = args(&MediaOptions::default(), dir, Some(Path::new("/t/ffmpeg")), None, 0);
        assert!(v.contains(&"--no-playlist".to_string()));
        assert!(v.contains(&"--merge-output-format".to_string()));
        assert!(v.iter().any(|x| x.contains("height<=1080") && x.contains("avc1")));
        assert!(v.contains(&"--no-overwrites".to_string()));
        let a = args(&MediaOptions { mode: MediaMode::AudioMp3, max_height: 720, playlist: true }, dir, Some(Path::new("/t/ffmpeg")), Some(Path::new("/t/deno")), 1000);
        assert!(a.windows(2).any(|w| w[0] == "--audio-format" && w[1] == "mp3"));
        assert!(a.windows(2).any(|w| w[0] == "--playlist-end" && w[1] == "200"));
        assert!(a.windows(2).any(|w| w[0] == "--js-runtimes" && w[1] == "deno:/t/deno"));
        assert!(a.windows(2).any(|w| w[0] == "--limit-rate" && w[1] == "1000"));
        // 沒有 FFmpeg：不要求合併、不寫封面
        let n = args(&MediaOptions::default(), dir, None, None, 0);
        assert!(!n.contains(&"--merge-output-format".to_string()) && !n.contains(&"--embed-thumbnail".to_string()));
        assert!(!n.contains(&"--embed-metadata".to_string()));
        assert!(n.windows(2).any(|w| w[0] == "-f" && !w[1].contains('+')), "沒有 FFmpeg 不要求合併：{n:?}");
    }

    #[test]
    fn only_finished_files_count_as_results() {
        let d = tempfile::tempdir().unwrap();
        for n in ["a [x].mp4", "a [x].f137.mp4.part", "b.ytdl", "c.m4a", ".hidden", "d.part-Frag3"] {
            std::fs::write(d.path().join(n), b"x").unwrap();
        }
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let names: Vec<String> = finished_files(d.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a [x].mp4", "c.m4a"]);
    }
}
