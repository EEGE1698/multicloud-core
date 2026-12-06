//! 直接下載（http／https）：檔名從伺服器或網址來、斷線續傳（Range）、限速、暫停、取消。
//! 寫成工作資料夾裡的 `.part`，下載完、大小對了才改成正式檔名。取消時 `.part` 留著，重試時接著下載。

use crate::jobs::JobCtx;
use crate::links::{last_segment, percent_decode};
use crate::sites::Fetch;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Windows 不能用的字元換成 `_`，太長的截短，空的叫 download。
pub fn safe_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    s = s.trim().trim_end_matches(['.', ' ']).to_string();
    let upper = s.split('.').next().unwrap_or("").to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "LPT1", "LPT2", "LPT3"];
    if reserved.contains(&upper.as_str()) {
        s = format!("_{s}");
    }
    if s.chars().count() > 180 {
        let (stem, ext) = match s.rfind('.') {
            Some(i) if s.len() - i <= 10 => (s[..i].to_string(), s[i..].to_string()),
            _ => (s.clone(), String::new()),
        };
        s = format!("{}{ext}", stem.chars().take(170).collect::<String>());
    }
    if s.is_empty() {
        "download".into()
    } else {
        s
    }
}

/// Content-Disposition 裡的檔名（`filename*=UTF-8''…` 優先）。
pub fn disposition_name(h: &str) -> Option<String> {
    let low = h.to_lowercase();
    if let Some(i) = low.find("filename*=") {
        let v = h[i + 10..].split(';').next()?.trim().trim_matches('"');
        let v = v.split_once("''").map(|(_, x)| x).unwrap_or(v);
        let d = percent_decode(v);
        if !d.is_empty() {
            return Some(d);
        }
    }
    if let Some(i) = low.find("filename=") {
        let v = h[i + 9..].split(';').next()?.trim().trim_matches('"');
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

/// 簡單的限速：每秒最多 `rate` 位元組（0＝不限）。
struct Throttle {
    rate: u64,
    start: Instant,
    sent: u64,
}

impl Throttle {
    fn take(&mut self, n: u64) {
        if self.rate == 0 {
            return;
        }
        self.sent += n;
        let should = Duration::from_secs_f64(self.sent as f64 / self.rate as f64);
        let el = self.start.elapsed();
        if should > el {
            std::thread::sleep(should - el);
        }
        if el > Duration::from_secs(5) {
            // 每 5 秒重新起算，免得暫停過後一口氣衝很快。
            self.start = Instant::now();
            self.sent = 0;
        }
    }
}

/// 下載到 `dir`，回傳下載好的檔案（`dir` 裡的正式檔名，跟已有的不重複）。
/// `rate`＝每秒最多位元組（0＝不限）。斷線會用 Range 從斷點續傳（最多 5 次）。
pub fn download(ctx: &JobCtx, fetch: &Fetch, dir: &Path, rate: u64) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| crate::error::io_text(&e))?;
    let part = dir.join(".download.part");
    let url = fetch.url.as_str();
    let agent = &fetch.agent;
    let mut name: Option<String> = None;
    let mut total: Option<u64> = None;
    let mut counted = 0u64;
    let mut throttle = Throttle {
        rate,
        start: Instant::now(),
        sent: 0,
    };
    let mut tries = 0;
    loop {
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let mut req = agent.get(url);
        if let Some(r) = &fetch.referer {
            req = req.set("Referer", r);
        }
        if have > 0 {
            req = req.set("Range", &format!("bytes={have}-"));
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(416, r)) if have > 0 => {
                // 要求的範圍超出檔案：上次其實已經下載完了（重開程式後 total 還不知道）。
                let full = r
                    .header("Content-Range")
                    .and_then(|v| v.rsplit('/').next())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .or(total);
                if full == Some(have) {
                    if name.is_none() {
                        name = last_segment(r.get_url()).or_else(|| last_segment(url));
                    }
                    ctx.set_totals(1, have);
                    if have > counted {
                        ctx.add_bytes(have - counted);
                    }
                    break;
                }
                // 暫存檔跟伺服器上的對不起來：從頭下載。
                let _ = std::fs::remove_file(&part);
                tries += 1;
                if tries > 5 {
                    return Err("伺服器不接受續傳".into());
                }
                continue;
            }
            Err(ureq::Error::Status(code, r)) => {
                return Err(format!("伺服器回應 {code} {}", r.status_text()));
            }
            Err(e) => {
                tries += 1;
                if tries > 5 {
                    return Err(format!("連不上：{e}"));
                }
                std::thread::sleep(Duration::from_secs(2 * tries));
                continue;
            }
        };
        if name.is_none() {
            name = resp
                .header("Content-Disposition")
                .and_then(disposition_name)
                .or_else(|| last_segment(resp.get_url()))
                .or_else(|| last_segment(url));
        }
        let resumed = resp.status() == 206 && have > 0;
        let len = resp.header("Content-Length").and_then(|v| v.parse::<u64>().ok());
        if total.is_none() {
            total = if resumed {
                resp.header("Content-Range")
                    .and_then(|v| v.rsplit('/').next())
                    .and_then(|v| v.parse::<u64>().ok())
                    .or(len.map(|l| l + have))
            } else {
                len
            };
            ctx.set_totals(1, total.unwrap_or(0));
        }
        let mut out = if resumed {
            let mut f = OpenOptions::new().append(true).open(&part).map_err(|e| crate::error::io_text(&e))?;
            f.seek(SeekFrom::End(0)).map_err(|e| crate::error::io_text(&e))?;
            f
        } else {
            // 伺服器不支援續傳：從頭來（已經算過的進度不重算）。
            File::create(&part).map_err(|e| crate::error::io_text(&e))?
        };
        let mut pos = if resumed { have } else { 0 };
        let mut reader = resp.into_reader();
        let mut buf = vec![0u8; 256 * 1024];
        let mut broke = None;
        loop {
            if ctx.checkpoint().is_err() {
                return Err("已取消".into());
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    broke = Some(e.to_string());
                    break;
                }
            };
            out.write_all(&buf[..n]).map_err(|e| format!("寫入失敗：{}", crate::error::io_text(&e)))?;
            pos += n as u64;
            if pos > counted {
                ctx.add_bytes(pos - counted);
                counted = pos;
            }
            throttle.take(n as u64);
        }
        out.sync_all().map_err(|e| crate::error::io_text(&e))?;
        drop(out);
        match (broke, total) {
            (None, Some(t)) if pos == t => break,
            (None, None) => break,
            (None, Some(t)) if pos > t => {
                return Err(format!("下載的大小（{pos}）比伺服器說的（{t}）還多，沒有使用"));
            }
            (b, _) => {
                tries += 1;
                if tries > 5 {
                    return Err(format!("下載一直中斷：{}", b.unwrap_or_else(|| "提早結束".into())));
                }
                std::thread::sleep(Duration::from_secs(tries));
            }
        }
    }
    let final_name = safe_name(&name.unwrap_or_else(|| "download".into()));
    let mut dest = dir.join(&final_name);
    if dest.exists() {
        dest = crate::fsops::free_name(dir, &final_name);
    }
    crate::fsops::rename_no_replace(&part, &dest).map_err(|e| e.text())?;
    ctx.file_done();
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_safe_for_windows() {
        assert_eq!(safe_name("a<b>:c?.txt"), "a_b__c_.txt");
        assert_eq!(safe_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_name("trailing. "), "trailing");
        assert_eq!(safe_name(""), "download");
        let long = format!("{}.mp4", "長".repeat(300));
        let s = safe_name(&long);
        assert!(s.ends_with(".mp4") && s.chars().count() <= 180, "{s}");
    }

    #[test]
    fn disposition_names() {
        assert_eq!(disposition_name("attachment; filename=\"a b.zip\""), Some("a b.zip".into()));
        assert_eq!(
            disposition_name("attachment; filename=\"fallback.zip\"; filename*=UTF-8''%E5%A0%B1%E5%91%8A.pdf"),
            Some("報告.pdf".into())
        );
        assert_eq!(disposition_name("inline"), None);
    }
}
