//! 百度網盤的擺渡：用 BaiduPCS-Go（外部程式，下載中心的「工具」安裝）做轉存、離線下載、下載。
//!
//! - 登入用你瀏覽器裡百度網盤的 Cookie（BDUSS＋STOKEN）。這是網頁版的非官方介面，有帳號風控風險。
//! - BaiduPCS-Go 的設定放在我們自己的資料夾（`BAIDUPCS_GO_CONFIG_DIR`），不動你電腦上原本的。
//! - 轉存只能存到「目前所在資料夾」，所以每個任務先切到它自己的資料夾；切資料夾＋轉存一次只做一個。
//! - 百度一般帳號並行超過 1 會被限速很久，所以下載一次一個、每個檔案一條連線（`-p 1 -l 1`）。
//! - 這裡只會建資料夾、轉存、加離線任務、下載；不會刪除或搬動你百度裡的任何東西。
//!
//! 未實測：BaiduPCS-Go 的輸出文字依原始碼與說明推測（成功、失敗、進度的格式）。

use crate::jobs::JobCtx;
use crate::tools::Tools;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn lock(m: &Mutex<()>) -> std::sync::MutexGuard<'_, ()> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Baidu {
    config_dir: PathBuf,
    /// 切資料夾、轉存、離線、登入（短指令）。
    ops: Mutex<()>,
    /// 下載（一次一個）。
    dl: Mutex<()>,
    /// 最近一次查的登入狀態（一分鐘內不再問）。
    who_cache: Mutex<Option<(Instant, Option<String>)>>,
}

/// 依行（`\n` 或 `\r`）讀輸出：BaiduPCS-Go 的進度用 `\r` 更新同一行。
fn spawn_reader(r: impl Read + Send + 'static, tx: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        let mut r = r;
        let mut buf = [0u8; 4096];
        let mut line = Vec::new();
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\n' || b == b'\r' {
                    if !line.is_empty() {
                        let _ = tx.send(String::from_utf8_lossy(&line).into_owned());
                        line.clear();
                    }
                } else {
                    line.push(b);
                }
            }
        }
        if !line.is_empty() {
            let _ = tx.send(String::from_utf8_lossy(&line).into_owned());
        }
    });
}

/// `1.23MB` → 位元組（BaiduPCS-Go 用 1024 進位）。
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let i = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let n: f64 = s[..i].trim().parse().ok()?;
    let mul = match s[i..].trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1u64,
        "KB" | "K" => 1 << 10,
        "MB" | "M" => 1 << 20,
        "GB" | "G" => 1 << 30,
        "TB" | "T" => 1 << 40,
        "PB" | "P" => 1 << 50,
        _ => return None,
    };
    (n.is_finite() && n >= 0.0).then(|| (n * mul as f64) as u64)
}

/// 進度行裡的（已下載，總共）：`[0] ↓ 3.60MB/24.53MB 1.20MB/s(…) in 3s, left 17s …`
pub fn parse_progress(l: &str) -> Option<(u64, u64)> {
    let i = l.find('↓')?;
    let rest = l[i + '↓'.len_utf8()..].trim_start();
    let pair = rest.split_whitespace().next()?;
    let (a, b) = pair.split_once('/')?;
    Some((parse_size(a)?, parse_size(b)?))
}

/// 輸出裡看起來像錯誤的那一行。
fn failure_line(out: &str) -> Option<String> {
    out.lines()
        .map(str::trim)
        .find(|l| ["错误", "失败", "失效", "不存在", "已取消", "过期", "error", "Error"].iter().any(|k| l.contains(k)))
        .map(str::to_string)
}

/// 換成看得懂的話（常見的百度錯誤）。
fn explain(line: &str) -> String {
    let hint = if line.contains("提取码") {
        "（提取碼不對）"
    } else if line.contains("失效") || line.contains("不存在") || line.contains("取消") {
        "（分享已經失效或被取消）"
    } else if line.contains("登录") || line.contains("BDUSS") || line.contains("未登录") {
        "（百度登入過期：到下載中心重新登入）"
    } else {
        ""
    };
    format!("百度：{line}{hint}")
}

impl Baidu {
    pub fn new(config_dir: PathBuf) -> Baidu {
        Baidu {
            config_dir,
            ops: Mutex::new(()),
            dl: Mutex::new(()),
            who_cache: Mutex::new(None),
        }
    }

    fn command(&self, tools: &Tools, args: &[&str]) -> Result<Command, String> {
        let exe = tools
            .find("baidupcs")
            .ok_or("找不到 BaiduPCS-Go：到下載中心的「工具」按「安裝」")?;
        std::fs::create_dir_all(&self.config_dir).map_err(|e| crate::error::io_text(&e))?;
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .env("BAIDUPCS_GO_CONFIG_DIR", &self.config_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::rclone::hide_window(&mut cmd);
        Ok(cmd)
    }

    /// 跑一個短指令，回傳全部輸出。
    fn run(&self, tools: &Tools, args: &[&str], timeout: Duration) -> Result<String, String> {
        let mut child = self
            .command(tools, args)?
            .spawn()
            .map_err(|e| format!("BaiduPCS-Go 啟動失敗：{e}"))?;
        let (tx, rx) = mpsc::channel();
        if let Some(o) = child.stdout.take() {
            spawn_reader(o, tx.clone());
        }
        if let Some(e) = child.stderr.take() {
            spawn_reader(e, tx.clone());
        }
        drop(tx);
        let start = Instant::now();
        let mut out = String::new();
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(l) => {
                    out.push_str(&l);
                    out.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if start.elapsed() > timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("BaiduPCS-Go 太久沒有回應".into());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = child.wait();
        Ok(out)
    }

    /// 用瀏覽器的百度 Cookie 登入。回傳帳號名稱。
    pub fn login(&self, tools: &Tools, bduss: &str, stoken: &str) -> Result<String, String> {
        let bduss = bduss.trim();
        let stoken = stoken.trim();
        if bduss.is_empty() {
            return Err("BDUSS 不能空白".into());
        }
        let ok_chars = |s: &str| s.chars().all(|c| c.is_ascii_graphic() && c != '"' && c != '\'');
        if !ok_chars(bduss) || !ok_chars(stoken) {
            return Err("BDUSS／STOKEN 只會有英數字與少數符號，請確認複製的是值本身".into());
        }
        let _g = lock(&self.ops);
        let b = format!("-bduss={bduss}");
        let s = format!("-stoken={stoken}");
        let mut args = vec!["login", b.as_str()];
        if !stoken.is_empty() {
            args.push(s.as_str());
        }
        let out = self.run(tools, &args, Duration::from_secs(60))?;
        *self.who_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if !out.contains("成功") {
            return Err(failure_line(&out).map(|l| explain(&l)).unwrap_or_else(|| format!("百度登入失敗：{}", out.trim())));
        }
        drop(_g);
        Ok(self.who(tools).unwrap_or_else(|| "已登入".into()))
    }

    /// 跟 [`Baidu::who`] 一樣，但一分鐘內問過就用上次的答案。
    pub fn who_cached(&self, tools: &Tools) -> Option<String> {
        let mut g = self.who_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, v)) = g.as_ref() {
            if t.elapsed() < Duration::from_secs(60) {
                return v.clone();
            }
        }
        let v = self.who(tools);
        *g = Some((Instant::now(), v.clone()));
        v
    }

    /// 目前登入的帳號（沒登入或沒裝 BaiduPCS-Go 是 `None`）。
    pub fn who(&self, tools: &Tools) -> Option<String> {
        tools.find("baidupcs")?;
        let out = self.run(tools, &["who"], Duration::from_secs(30)).ok()?;
        if out.contains("uid: 0") || !out.contains("uid") {
            return None;
        }
        let name = out
            .split("用户名:")
            .nth(1)
            .map(|r| r.split([',', '\n']).next().unwrap_or("").trim().to_string())
            .filter(|n| !n.is_empty());
        Some(name.unwrap_or_else(|| "已登入".into()))
    }

    fn files_in(&self, tools: &Tools, dir: &str) -> Option<u64> {
        let out = self.run(tools, &["ls", dir], Duration::from_secs(60)).ok()?;
        let num = |key: &str| {
            out.split(key)
                .nth(1)
                .and_then(|r| r.trim_start().split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse::<u64>().ok()))
        };
        Some(num("文件总数:").unwrap_or(0) + num("目录总数:").unwrap_or(0))
    }

    /// 把分享連結（＋提取碼）轉存到你百度裡的 `dir`（不存在就建）。
    pub fn transfer(&self, tools: &Tools, ctx: &JobCtx, link: &str, code: Option<&str>, dir: &str) -> Result<(), String> {
        let _g = lock(&self.ops);
        if ctx.is_cancelled() {
            return Err("已取消".into());
        }
        ctx.set_message("轉存到你的百度網盤…");
        let _ = self.run(tools, &["mkdir", dir], Duration::from_secs(60))?;
        let out = self.run(tools, &["cd", dir], Duration::from_secs(60))?;
        if let Some(l) = failure_line(&out) {
            return Err(explain(&l));
        }
        let mut args = vec!["transfer", link];
        if let Some(c) = code.filter(|c| !c.is_empty()) {
            args.push(c);
        }
        let out = self.run(tools, &args, Duration::from_secs(300))?;
        if !out.contains("成功") {
            if let Some(l) = failure_line(&out) {
                return Err(explain(&l));
            }
        }
        // 確認真的存進去了（看資料夾裡有沒有東西）。
        match self.files_in(tools, dir) {
            Some(0) => Err(format!("百度：轉存後資料夾是空的（{}）", out.trim().lines().last().unwrap_or(""))),
            _ => Ok(()),
        }
    }

    /// 交給百度離線下載（磁力、http）。存到你百度裡的 `dir`。
    pub fn offline(&self, tools: &Tools, url: &str, dir: &str) -> Result<String, String> {
        let _g = lock(&self.ops);
        let _ = self.run(tools, &["mkdir", dir], Duration::from_secs(60))?;
        let p = format!("-path={dir}");
        let out = self.run(tools, &["offlinedl", "add", p.as_str(), url], Duration::from_secs(120))?;
        if out.contains("成功") {
            return Ok(out.lines().find(|l| l.contains("成功")).unwrap_or("").trim().to_string());
        }
        Err(failure_line(&out).map(|l| explain(&l)).unwrap_or_else(|| format!("百度離線下載沒有成功：{}", out.trim())))
    }

    /// 下載你百度裡的 `remote`（檔案或資料夾）到本機 `saveto`。暫停＝停掉，繼續時重新啟動接著下載。
    pub fn download(&self, tools: &Tools, ctx: &JobCtx, remote: &str, saveto: &Path, rate: u64) -> Result<(), String> {
        let _g = lock(&self.dl);
        std::fs::create_dir_all(saveto).map_err(|e| crate::error::io_text(&e))?;
        // 限速只能寫進設定檔（沒有每次指令的參數）。
        let r = if rate == 0 { "0".to_string() } else { format!("{}KB", (rate / 1024).max(1)) };
        let _ = self.run(tools, &["config", "set", "-max_download_rate", r.as_str()], Duration::from_secs(30));
        let save = crate::loc::display(saveto);
        let mut counted = 0u64;
        loop {
            ctx.set_message("從你的百度網盤下載…");
            let mut child = self
                .command(tools, &["download", remote, "--saveto", save.as_str(), "-p", "1", "-l", "1", "--retry", "5"])?
                .spawn()
                .map_err(|e| format!("BaiduPCS-Go 啟動失敗：{e}"))?;
            let (tx, rx) = mpsc::channel();
            if let Some(o) = child.stdout.take() {
                spawn_reader(o, tx.clone());
            }
            if let Some(e) = child.stderr.take() {
                spawn_reader(e, tx.clone());
            }
            drop(tx);
            let mut errors = Vec::new();
            let mut paused = false;
            loop {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(l) => {
                        if let Some((done, total)) = parse_progress(&l) {
                            ctx.set_totals(1, total);
                            if done > counted {
                                ctx.add_bytes(done - counted);
                                counted = done;
                            }
                        } else if let Some(e) = failure_line(&l) {
                            errors.push(e);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if ctx.is_cancelled() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("已取消".into());
                }
                if ctx.is_paused() {
                    let _ = child.kill();
                    let _ = child.wait();
                    paused = true;
                    break;
                }
            }
            if paused {
                if ctx.checkpoint().is_err() {
                    return Err("已取消".into());
                }
                continue;
            }
            let st = child.wait().map_err(|e| e.to_string())?;
            let any = std::fs::read_dir(saveto).map(|mut d| d.next().is_some()).unwrap_or(false);
            if !any {
                return Err(errors
                    .pop()
                    .map(|l| explain(&l))
                    .unwrap_or_else(|| format!("百度下載沒有成功（BaiduPCS-Go 結束代碼 {:?}）", st.code())));
            }
            for e in errors {
                ctx.error(remote, &explain(&e));
            }
            ctx.set_message("");
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_progress_are_read() {
        assert_eq!(parse_size("512B"), Some(512));
        assert_eq!(parse_size("1.50KB"), Some(1536));
        assert_eq!(parse_size("2MB"), Some(2 << 20));
        assert_eq!(parse_size("x"), None);
        assert_eq!(
            parse_progress("[0] ↓ 3.00MB/24.00MB 1.20MB/s(1.20MB/s) in 3s, left 17s ............"),
            Some((3 << 20, 24 << 20))
        );
        assert_eq!(parse_progress("下载完成"), None);
    }

    #[test]
    fn failures_are_explained() {
        let out = "开始转存\n转存失败, 提取码错误\n";
        let l = failure_line(out).unwrap();
        assert!(explain(&l).contains("提取碼不對"), "{l}");
        assert_eq!(failure_line("转存成功"), None);
    }
}
