//! rclone：雲端的手腳。程式自己開一個只聽本機的 `rclone rcd`（遠端控制服務），用 HTTP 叫它做事；
//! 新增帳號（要開瀏覽器登入的那種）用 rclone 的命令列。設定檔是程式自己的一份（不碰你原本的 rclone 設定）。
//!
//! 永遠不叫 rclone 刪除東西：沒有 `operations/delete`、`deletefile`、`purge`、`cleanup`；
//! 只用列目錄、複製、搬移（含搬進回收區）、建資料夾、移除「已經空了」的資料夾。

use crate::error::ApiError;
use crate::loc::display;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 不覆蓋：目的地已經有同名的就不寫（rclone 的 `--ignore-existing`）。每一個複製、搬移都帶著它——
/// 少了它，rclone 的搬移會先把目的地已有的檔案刪掉再搬。
pub fn no_overwrite() -> Value {
    json!({"IgnoreExisting": true})
}

/// 允許的 rc 指令（白名單）。任何會刪除東西的指令都不在這裡，叫了直接拒絕。
const ALLOWED: &[&str] = &[
    "rc/noop",
    "core/version",
    "core/stats",
    "core/stats-delete",
    "core/bwlimit",
    "config/listremotes",
    "config/get",
    "config/providers",
    "job/status",
    "job/stop",
    "operations/list",
    "operations/stat",
    "operations/about",
    "operations/fsinfo",
    "operations/mkdir",
    "operations/rmdir",
    "operations/copyfile",
    "operations/movefile",
    "operations/publiclink",
    "sync/move",
    "backend/command",
];

/// 允許的 `backend/command` 子指令。
const ALLOWED_BACKEND: &[&str] = &["addurl", "decompress", "features"];

fn b64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let n = match chunk.len() {
            3 => (chunk[0] as u32) << 16 | (chunk[1] as u32) << 8 | chunk[2] as u32,
            2 => (chunk[0] as u32) << 16 | (chunk[1] as u32) << 8,
            _ => (chunk[0] as u32) << 16,
        };
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

struct Daemon {
    child: Child,
    port: u16,
    auth: String,
}

pub struct Rclone {
    exe: Mutex<Option<PathBuf>>,
    search_path: bool,
    /// 程式自己的 rclone 設定檔。
    pub config: PathBuf,
    /// 放 rclone.exe、紀錄 rcd 行程編號的資料夾。
    pub data_dir: PathBuf,
    daemon: Mutex<Option<Daemon>>,
    /// 限速（rclone 的 `上傳:下載` 格式，`off`＝不限）。rcd 啟動時帶上，改了就即時套用。
    bwlimit: Mutex<String>,
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "rclone.exe"
    } else {
        "rclone"
    }
}

#[cfg(windows)]
pub fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW：不要閃出黑色命令列視窗。
    cmd.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
pub fn hide_window(_cmd: &mut Command) {}

/// 找 rclone：程式資料夾（下載的放這裡）、程式旁邊、PATH。
pub fn find_exe(data_dir: &Path, search_path: bool) -> Option<PathBuf> {
    let mut cands = vec![data_dir.join(exe_name())];
    if search_path {
        if let Ok(me) = std::env::current_exe() {
            if let Some(d) = me.parent() {
                cands.push(d.join(exe_name()));
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for d in std::env::split_paths(&paths) {
                cands.push(d.join(exe_name()));
            }
        }
    }
    cands.into_iter().find(|p| p.is_file())
}

fn free_port() -> std::io::Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

impl Rclone {
    /// `search_path`＝也找程式旁邊與 PATH（測試時關掉，模擬「沒有 rclone」）。
    pub fn new(data_dir: PathBuf, search_path: bool) -> Rclone {
        let exe = find_exe(&data_dir, search_path);
        Rclone {
            exe: Mutex::new(exe),
            search_path,
            config: data_dir.join("rclone.conf"),
            data_dir,
            daemon: Mutex::new(None),
            bwlimit: Mutex::new("off".into()),
        }
    }

    pub fn exe(&self) -> Option<PathBuf> {
        let mut g = self.exe.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().map(|p| !p.is_file()).unwrap_or(true) {
            *g = find_exe(&self.data_dir, self.search_path);
        }
        g.clone()
    }

    /// 換一個 rclone 執行檔（使用者自己指定，或剛下載好）。
    pub fn set_exe(&self, p: PathBuf) {
        *self.exe.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
        self.stop();
    }

    fn need_exe(&self) -> Result<PathBuf, ApiError> {
        self.exe().ok_or_else(|| {
            ApiError::new(
                "no_rclone",
                "找不到 rclone。到「新增帳號」按「下載 rclone」，或把 rclone.exe 放到 mcm.exe 旁邊",
            )
        })
    }

    pub fn version(&self) -> Option<String> {
        let exe = self.exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg("version").stdin(Stdio::null()).stderr(Stdio::null());
        hide_window(&mut cmd);
        let out = cmd.output().ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(|l| l.trim().to_string())
    }

    fn pid_file(&self) -> PathBuf {
        self.data_dir.join("rcd.pid")
    }

    /// 上次程式不正常結束留下的 rcd：結束它（它是我們自己開的）。
    fn reap_orphan(&self) {
        let Ok(s) = std::fs::read_to_string(self.pid_file()) else { return };
        let Ok(pid) = s.trim().parse::<u32>() else { return };
        if pid == 0 {
            return;
        }
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("taskkill");
            c.args(["/PID", &pid.to_string(), "/F"]);
            c
        } else {
            let mut c = Command::new("kill");
            c.arg(pid.to_string());
            c
        };
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        hide_window(&mut cmd);
        let _ = cmd.status();
        let _ = std::fs::remove_file(self.pid_file());
    }

    fn start(&self) -> Result<Daemon, ApiError> {
        let exe = self.need_exe()?;
        std::fs::create_dir_all(&self.data_dir)
            .map_err(|e| ApiError::io("建不了資料夾", &display(&self.data_dir), &e))?;
        self.reap_orphan();
        let port = free_port().map_err(|e| ApiError::new("rclone", format!("找不到可用的連接埠：{e}")))?;
        let pass = crate::fsops::unique_suffix();
        let mut cmd = Command::new(exe);
        cmd.arg("rcd")
            .arg(format!("--rc-addr=127.0.0.1:{port}"))
            .arg("--rc-user=mcm")
            .arg(format!("--rc-pass={pass}"))
            .arg(format!("--config={}", display(&self.config)))
            .arg("--rc-job-expire-duration=2h")
            .arg(format!("--bwlimit={}", self.bwlimit.lock().unwrap_or_else(|e| e.into_inner())))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        hide_window(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| ApiError::new("rclone", format!("rclone 啟動失敗：{e}")))?;
        let _ = std::fs::write(self.pid_file(), child.id().to_string());
        // rclone 的訊息讀掉，免得管線塞滿卡住它。
        if let Some(err) = child.stderr.take() {
            std::thread::spawn(move || {
                let r = BufReader::new(err);
                for _ in r.lines() {}
            });
        }
        let auth = format!("Basic {}", b64(format!("mcm:{pass}").as_bytes()));
        let d = Daemon { child, port, auth };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() && raw_call(&d, "rc/noop", &json!({})).is_ok() {
                return Ok(d);
            }
            if Instant::now() > deadline {
                let mut d = d;
                let _ = d.child.kill();
                return Err(ApiError::new("rclone", "rclone 沒有在 15 秒內就緒"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// 呼叫 rc 指令（只允許白名單）。rcd 還沒開或掛了就重開一次。
    pub fn rc(&self, cmd: &str, params: Value) -> Result<Value, ApiError> {
        if !ALLOWED.contains(&cmd) {
            return Err(ApiError::internal(format!("rclone 指令不在允許清單：{cmd}")));
        }
        if cmd == "backend/command" {
            let sub = params["command"].as_str().unwrap_or("");
            if !ALLOWED_BACKEND.contains(&sub) {
                return Err(ApiError::internal(format!("rclone backend 指令不在允許清單：{sub}")));
            }
            // 解壓縮可以順便刪掉原本的壓縮檔：不准（沒有刪除）。
            if params["opt"].get("delete-src-file").is_some() {
                return Err(ApiError::internal("不允許刪除來源檔的選項"));
            }
        }
        self.rc_unchecked(cmd, params)
    }

    /// 可能很久的操作（複製、搬移）：交給 rclone 在背景做，這裡每隔一下問進度，直到做完。
    /// 不會因為等太久而斷線（同步呼叫等超過讀取逾時就會斷）。`cancel()` 變成真就叫 rclone 停。
    pub fn rc_long(&self, cmd: &str, mut params: Value, cancel: &dyn Fn() -> bool) -> Result<Value, ApiError> {
        params["_async"] = json!(true);
        let jobid = self.rc(cmd, params)?["jobid"]
            .as_u64()
            .ok_or_else(|| ApiError::new("rclone", "rclone 沒有回傳工作編號"))?;
        let mut wait = Duration::from_millis(5);
        let mut stopped = false;
        loop {
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(300));
            if cancel() && !stopped {
                let _ = self.rc("job/stop", json!({"jobid": jobid}));
                stopped = true;
            }
            let st = self.rc("job/status", json!({"jobid": jobid}))?;
            if !st["finished"].as_bool().unwrap_or(false) {
                continue;
            }
            if stopped {
                return Err(ApiError::new("cancelled", "已取消"));
            }
            if st["success"].as_bool().unwrap_or(false) {
                return Ok(st["output"].clone());
            }
            return Err(ApiError::new("rclone", rclone_text(st["error"].as_str().unwrap_or("rclone 回報失敗"))));
        }
    }

    /// 丟掉程式自己的暫存檔（雙向同步上傳到雲端的 `.mc-staging-<16 位十六進位>`）。
    /// 這是唯一會叫 rclone 刪檔的地方，而且只認這個名字格式：你的檔案不可能長這樣。
    pub fn delete_staging(&self, fs: &str, path: &str) -> Result<(), ApiError> {
        let name = path.rsplit('/').next().unwrap_or("");
        let hex = name.strip_prefix(".mc-staging-").unwrap_or("");
        if hex.len() != 16 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ApiError::internal(format!("拒絕刪除：{name} 不是程式的暫存檔")));
        }
        match self.rc_unchecked("operations/deletefile", json!({"fs": fs, "remote": path})) {
            Ok(_) => Ok(()),
            // 本來就不在＝已經丟掉了（讓重試安全）。只認 rclone 回報的「找不到」，不含「找不到 rclone」。
            Err(e) if e.code == "rclone" && (e.message.contains("找不到") || e.message.to_lowercase().contains("not found")) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn rc_unchecked(&self, cmd: &str, params: Value) -> Result<Value, ApiError> {
        for attempt in 0..2 {
            let mut g = self.daemon.lock().unwrap_or_else(|e| e.into_inner());
            let dead = match g.as_mut() {
                Some(d) => matches!(d.child.try_wait(), Ok(Some(_)) | Err(_)),
                None => true,
            };
            if dead {
                *g = Some(self.start()?);
            }
            let d = g.as_ref().expect("剛啟動");
            let port = d.port;
            let auth = d.auth.clone();
            drop(g);
            match raw_call_port(port, &auth, cmd, &params) {
                Err(CallErr::Transport(m)) if attempt == 0 => {
                    // 連不上：rclone 真的結束了才重開再試一次（還活著就不能殺，別的傳輸正在用它）。
                    let dead = match self.daemon.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                        Some(d) => matches!(d.child.try_wait(), Ok(Some(_)) | Err(_)),
                        None => true,
                    };
                    if !dead {
                        return Err(ApiError::new("rclone", format!("rclone 沒有回應：{m}")));
                    }
                    self.stop();
                    continue;
                }
                Err(CallErr::Transport(m)) => return Err(ApiError::new("rclone", m)),
                Err(CallErr::Rclone(m)) => return Err(ApiError::new("rclone", rclone_text(&m))),
                Ok(v) => return Ok(v),
            }
        }
        Err(ApiError::new("rclone", "rclone 沒有回應"))
    }

    /// 換限速：存起來（之後啟動的 rcd 會帶上），rcd 正在跑就馬上套用。
    pub fn set_bwlimit(&self, rate: String) {
        *self.bwlimit.lock().unwrap_or_else(|e| e.into_inner()) = rate.clone();
        let running = self.daemon.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        if running {
            let _ = self.rc("core/bwlimit", json!({"rate": rate}));
        }
    }

    /// 結束 rcd（設定檔換了、程式要結束）。
    pub fn stop(&self) {
        let mut g = self.daemon.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut d) = g.take() {
            let _ = d.child.kill();
            let _ = d.child.wait();
            let _ = std::fs::remove_file(self.pid_file());
        }
    }

    /// 跑一次 rclone 命令列（新增帳號用）。每一行輸出交給 `on_line`；`cancel()` 變成真就結束它。
    /// 回傳（成功與否，全部輸出）。
    pub fn run_cli(
        &self,
        args: &[String],
        stdin: Option<&str>,
        timeout: Duration,
        cancel: &dyn Fn() -> bool,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(bool, String), ApiError> {
        let exe = self.need_exe()?;
        std::fs::create_dir_all(&self.data_dir)
            .map_err(|e| ApiError::io("建不了資料夾", &display(&self.data_dir), &e))?;
        let mut cmd = Command::new(exe);
        cmd.arg(format!("--config={}", display(&self.config)))
            .args(args)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        hide_window(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| ApiError::new("rclone", format!("rclone 啟動失敗：{e}")))?;
        if let (Some(text), Some(mut w)) = (stdin, child.stdin.take()) {
            use std::io::Write;
            let _ = w.write_all(text.as_bytes());
            // 關掉，讓 rclone 讀到結尾。
        }
        let (tx, rx) = mpsc::channel::<String>();
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            let tx = tx.clone();
            readers.push(std::thread::spawn(move || {
                for l in BufReader::new(out).lines().map_while(Result::ok) {
                    let _ = tx.send(l);
                }
            }));
        }
        if let Some(err) = child.stderr.take() {
            let tx = tx.clone();
            readers.push(std::thread::spawn(move || {
                for l in BufReader::new(err).lines().map_while(Result::ok) {
                    let _ = tx.send(l);
                }
            }));
        }
        drop(tx);
        let deadline = Instant::now() + timeout;
        let mut text = String::new();
        fn take(l: String, text: &mut String, on_line: &mut dyn FnMut(&str)) {
            on_line(&l);
            text.push_str(&l);
            text.push('\n');
        }
        let status = loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(l) => take(l, &mut text, on_line),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // 兩個輸出都關了：等它結束。
                    if let Ok(Some(st)) = child.try_wait() {
                        break Ok(st);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            if let Ok(Some(st)) = child.try_wait() {
                break Ok(st);
            }
            if cancel() {
                let _ = child.kill();
                let _ = child.wait();
                break Err(ApiError::new("cancelled", "已取消"));
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break Err(ApiError::new("timeout", "等太久了（登入沒有完成？）"));
            }
        };
        for r in readers {
            let _ = r.join();
        }
        while let Ok(l) = rx.try_recv() {
            take(l, &mut text, on_line);
        }
        status.map(|st| (st.success(), text))
    }

    /// 把密碼轉成 rclone 設定檔用的格式（`rclone obscure`；從標準輸入給，不放在命令列上）。
    pub fn obscure(&self, secret: &str) -> Result<String, ApiError> {
        let (ok, out) = self.run_cli(
            &["obscure".to_string(), "-".to_string()],
            Some(secret),
            Duration::from_secs(30),
            &|| false,
            &mut |_| {},
        )?;
        let line = out.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        if !ok || line.is_empty() || line.contains(' ') {
            return Err(ApiError::new("rclone", "rclone 沒辦法處理這個密碼"));
        }
        Ok(line.to_string())
    }

    /// 設定檔裡的帳號：（名稱，rclone 類型）。直接讀檔，不用開 rclone。
    pub fn remotes(&self) -> Vec<(String, String)> {
        let Ok(text) = std::fs::read_to_string(&self.config) else {
            return Vec::new();
        };
        parse_remotes(&text)
    }

    /// 這個帳號在設定檔裡的那一段原文（移除前備份用）。
    pub fn section_text(&self, name: &str) -> Option<String> {
        let text = std::fs::read_to_string(&self.config).ok()?;
        let mut out = String::new();
        let mut inside = false;
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with('[') && t.ends_with(']') {
                inside = &t[1..t.len() - 1] == name;
            }
            if inside {
                out.push_str(line);
                out.push('\n');
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// 某個 rclone 類型的設定項目裡，哪些是密碼（要先轉成 rclone 的格式）。類型不存在回傳 `None`。
    pub fn password_options(&self, kind: &str) -> Result<Option<Vec<String>>, ApiError> {
        let v = self.rc("config/providers", json!({}))?;
        let Some(list) = v["providers"].as_array() else {
            return Ok(None);
        };
        for p in list {
            let names = [p["Name"].as_str(), p["Prefix"].as_str()];
            if names.contains(&Some(kind)) {
                let pw = p["Options"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter(|o| o["IsPassword"].as_bool().unwrap_or(false))
                            .filter_map(|o| o["Name"].as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                return Ok(Some(pw));
            }
        }
        Ok(None)
    }

    /// 一組傳輸的統計：（已傳位元組，完成的檔案數＝傳完＋在雲端直接搬好的）。
    pub fn group_counts(&self, group: &str) -> (u64, u64) {
        match self.rc("core/stats", json!({"group": group})) {
            Ok(v) => (
                v["bytes"].as_u64().unwrap_or(0),
                v["transfers"].as_u64().unwrap_or(0) + v["renames"].as_u64().unwrap_or(0),
            ),
            Err(_) => (0, 0),
        }
    }

    /// 用完的統計丟掉（不然 rclone 會一直留著）。
    pub fn drop_group(&self, group: &str) {
        let _ = self.rc("core/stats-delete", json!({"group": group}));
    }
}

/// 解析 rclone.conf：`[名稱]` 底下的 `type = xxx`。
pub fn parse_remotes(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') && t.len() > 2 {
            cur = Some(t[1..t.len() - 1].to_string());
            continue;
        }
        if let (Some(name), Some((k, v))) = (cur.as_ref(), t.split_once('=')) {
            if k.trim() == "type" && !out.iter().any(|(n, _)| n == name) {
                out.push((name.clone(), v.trim().to_string()));
            }
        }
    }
    out
}

/// rclone 的帳號名稱規則（加上：至少兩個字，免得跟 Windows 的 `C:` 這種磁碟機代號混在一起）。
pub fn check_remote_name(name: &str) -> Result<(), String> {
    let n = name.chars().count();
    if !(2..=32).contains(&n) {
        return Err("名稱要 2 到 32 個字".into());
    }
    let ok_char = |c: char| c.is_alphanumeric() || "_.+@- ".contains(c);
    if let Some(c) = name.chars().find(|c| !ok_char(*c)) {
        return Err(format!("名稱不能有「{c}」（可以用文字、數字、空白和 _ . + @ -）"));
    }
    if name.starts_with('-') || name.starts_with(' ') || name.ends_with(' ') {
        return Err("名稱不能用 - 或空白開頭，也不能用空白結尾".into());
    }
    Ok(())
}

impl Drop for Rclone {
    fn drop(&mut self) {
        self.stop();
    }
}

enum CallErr {
    Transport(String),
    Rclone(String),
}

fn raw_call(d: &Daemon, cmd: &str, params: &Value) -> Result<Value, CallErr> {
    raw_call_port(d.port, &d.auth, cmd, params)
}

fn raw_call_port(port: u16, auth: &str, cmd: &str, params: &Value) -> Result<Value, CallErr> {
    let url = format!("http://127.0.0.1:{port}/{cmd}");
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(600))
        .try_proxy_from_env(false)
        .build();
    match agent.post(&url).set("Authorization", auth).send_json(params.clone()) {
        Ok(r) => r
            .into_json::<Value>()
            .map_err(|e| CallErr::Transport(format!("rclone 回應讀不懂：{e}"))),
        Err(ureq::Error::Status(_code, r)) => {
            let v: Value = r.into_json().unwrap_or(json!({}));
            Err(CallErr::Rclone(
                v["error"].as_str().unwrap_or("rclone 回報錯誤").to_string(),
            ))
        }
        Err(e) => Err(CallErr::Transport(format!("連不上 rclone：{e}"))),
    }
}

/// 官方下載站。
pub const DOWNLOAD_BASE: &str = "https://downloads.rclone.org";

/// 這台電腦要下載哪一個版本（官方檔名的結尾）。
pub fn platform_suffix() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => "windows-arm64",
        ("windows", "x86") => "windows-386",
        ("windows", _) => "windows-amd64",
        ("linux", "aarch64") => "linux-arm64",
        ("linux", _) => "linux-amd64",
        ("macos", "aarch64") => "osx-arm64",
        ("macos", _) => "osx-amd64",
        _ => "linux-amd64",
    }
}

/// 下載用的連線。本機位址不走代理（ureq 2 不看 NO_PROXY）。
fn http_agent(base: &str) -> ureq::Agent {
    let local = ["http://127.0.0.1", "http://localhost", "http://[::1]"]
        .iter()
        .any(|p| base.starts_with(p));
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .try_proxy_from_env(!local)
        .build()
}

fn get_text(agent: &ureq::Agent, url: &str, limit: u64) -> Result<String, String> {
    let r = agent.get(url).call().map_err(|e| format!("下載失敗：{url}（{e}）"))?;
    let mut s = String::new();
    r.into_reader()
        .take(limit)
        .read_to_string(&mut s)
        .map_err(|e| format!("下載失敗：{url}（{e}）"))?;
    Ok(s)
}

/// `rclone v1.71.2` → `v1.71.2`（只接受「v數字.數字.數字」，免得組出奇怪的網址）。
pub fn parse_version_txt(s: &str) -> Option<String> {
    let v = s.split_whitespace().find(|t| t.starts_with('v'))?;
    let parts: Vec<&str> = v[1..].split('.').collect();
    (parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())))
        .then(|| v.to_string())
}

/// SHA256SUMS 裡某個檔名的雜湊（小寫十六進位）。
pub fn sum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let h = it.next()?;
        let f = it.next()?.trim_start_matches('*');
        (f == file && h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| h.to_lowercase())
    })
}

impl Rclone {
    /// 從官方站下載最新版 rclone，核對 SHA-256，解出執行檔放到程式資料夾。
    /// 回傳（版本，執行檔路徑）。`progress(已下載, 總大小)`。
    pub fn download_latest(
        &self,
        base: &str,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &dyn Fn() -> bool,
    ) -> Result<(String, PathBuf), String> {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        let base = base.trim_end_matches('/');
        let agent = http_agent(base);
        let ver = parse_version_txt(&get_text(&agent, &format!("{base}/version.txt"), 1024)?)
            .ok_or("官方站回的版本號看不懂")?;
        let file = format!("rclone-{ver}-{}.zip", platform_suffix());
        let sums = get_text(&agent, &format!("{base}/{ver}/SHA256SUMS"), 256 * 1024)?;
        let want = sum_for(&sums, &file).ok_or_else(|| format!("核對清單裡沒有 {file}"))?;
        std::fs::create_dir_all(&self.data_dir).map_err(|e| crate::error::io_text(&e))?;
        let tmp_zip = self
            .data_dir
            .join(format!("{}{}.zip", crate::fsops::PARTIAL_PREFIX, crate::fsops::unique_suffix()));
        let result = (|| -> Result<PathBuf, String> {
            let url = format!("{base}/{ver}/{file}");
            let r = agent.get(&url).call().map_err(|e| format!("下載失敗：{url}（{e}）"))?;
            let total = r.header("Content-Length").and_then(|v| v.parse::<u64>().ok());
            let mut reader = r.into_reader().take(400 * 1024 * 1024);
            let mut out = std::fs::File::create(&tmp_zip).map_err(|e| crate::error::io_text(&e))?;
            let mut hasher = Sha256::new();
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
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(|e| crate::error::io_text(&e))?;
                got += n as u64;
                progress(got, total);
            }
            out.sync_all().map_err(|e| crate::error::io_text(&e))?;
            drop(out);
            let have: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
            if have != want {
                return Err(format!("下載的檔案核對不符（SHA-256 應為 {want}，實際 {have}），沒有使用"));
            }
            let f = std::fs::File::open(&tmp_zip).map_err(|e| crate::error::io_text(&e))?;
            let mut zip = zip::ZipArchive::new(f).map_err(|e| format!("壓縮檔打不開：{e}"))?;
            let inner = format!("rclone-{ver}-{}/{}", platform_suffix(), exe_name());
            let mut ent = zip
                .by_name(&inner)
                .map_err(|_| format!("壓縮檔裡沒有 {inner}"))?;
            let tmp_exe = self
                .data_dir
                .join(format!("{}{}", crate::fsops::PARTIAL_PREFIX, crate::fsops::unique_suffix()));
            {
                let mut o = std::fs::File::create(&tmp_exe).map_err(|e| crate::error::io_text(&e))?;
                std::io::copy(&mut ent, &mut o).map_err(|e| format!("解壓縮失敗：{e}"))?;
                o.sync_all().map_err(|e| crate::error::io_text(&e))?;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp_exe, std::fs::Permissions::from_mode(0o755));
            }
            let dest = self.data_dir.join(exe_name());
            self.stop();
            if dest.exists() {
                // 舊版留一份（程式自己下載的工具，不是你的資料；再舊的那份換掉）。
                let old = self.data_dir.join(if cfg!(windows) { "rclone.old.exe" } else { "rclone.old" });
                let _ = std::fs::remove_file(&old);
                std::fs::rename(&dest, &old).map_err(|e| format!("舊版 rclone 移不開：{}", crate::error::io_text(&e)))?;
            }
            std::fs::rename(&tmp_exe, &dest).map_err(|e| crate::error::io_text(&e))?;
            Ok(dest)
        })();
        let _ = std::fs::remove_file(&tmp_zip);
        let dest = result?;
        self.set_exe(dest.clone());
        Ok((ver, dest))
    }
}

/// rclone 的英文錯誤訊息：常見的幾種翻成白話，其餘照原文附上。
pub fn rclone_text(m: &str) -> String {
    let l = m.to_lowercase();
    let hint = if l.contains("directory not found") || l.contains("object not found") || l.contains("not found") {
        "找不到"
    } else if l.contains("couldn't find section in config file") || l.contains("didn't find section") {
        "找不到這個帳號（設定檔裡沒有）"
    } else if l.contains("token") && (l.contains("expired") || l.contains("invalid")) {
        "登入過期了，請到帳號設定重新登入"
    } else if l.contains("quota") || l.contains("insufficient storage") || l.contains("storage quota") {
        "雲端空間不夠"
    } else if l.contains("rate limit") || l.contains("too many requests") || l.contains("429") {
        "雲端暫時限流，稍後會再試"
    } else if l.contains("permission") || l.contains("forbidden") || l.contains("403") {
        "沒有權限"
    } else {
        ""
    };
    if hint.is_empty() {
        format!("rclone：{m}")
    } else {
        format!("{hint}（rclone：{m}）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64(b"mcm:pass"), "bWNtOnBhc3M=");
    }

    #[test]
    fn nothing_that_deletes_is_allowed() {
        for bad in [
            "operations/delete",
            "operations/deletefile",
            "operations/purge",
            "operations/cleanup",
            "operations/rmdirs",
            "sync/sync",
            "sync/bisync",
            "config/delete",
            "core/command",
        ] {
            assert!(!ALLOWED.contains(&bad), "{bad}");
        }
        let r = Rclone::new(std::env::temp_dir().join("mcm-test-rclone-none"), false);
        assert_eq!(r.rc("operations/purge", json!({})).unwrap_err().code, "internal");
        assert_eq!(
            r.rc("backend/command", json!({"command": "cleanup"})).unwrap_err().code,
            "internal"
        );
    }

    #[test]
    fn only_staging_names_can_be_deleted() {
        let r = Rclone::new(std::env::temp_dir().join("mcm-test-rclone-none"), false);
        for bad in ["photo.jpg", "a/.mc-staging-xyz", ".mc-staging-0123456789abcde", ".mc-staging-0123456789abcdef0", "x/.mc-staging-0123456789abcdeg"] {
            let e = r.delete_staging("gd:", bad).unwrap_err();
            assert!(e.message.contains("拒絕刪除"), "{bad}: {e:?}");
        }
        // 名字對的才會真的去找 rclone（這裡沒有 rclone，所以是另一種錯）
        let e = r.delete_staging("gd:", "dir/.mc-staging-0123456789abcdef").unwrap_err();
        assert!(!e.message.contains("拒絕刪除"), "{e:?}");
    }

    #[test]
    fn config_sections_and_names() {
        let conf = "[gd]\ntype = drive\ntoken = {\"a\":1}\n\n[my mega]\nuser = x\ntype=mega\n[empty]\n";
        assert_eq!(
            parse_remotes(conf),
            vec![("gd".into(), "drive".into()), ("my mega".into(), "mega".into())]
        );
        assert!(check_remote_name("GoogleDrive").is_ok());
        assert!(check_remote_name("我的 雲端-2").is_ok());
        assert!(check_remote_name("C").is_err());
        assert!(check_remote_name("a:b").is_err());
        assert!(check_remote_name("-ab").is_err());
        assert!(check_remote_name("ab ").is_err());
    }

    #[test]
    fn download_metadata_parsing() {
        assert_eq!(parse_version_txt("rclone v1.71.2\n"), Some("v1.71.2".into()));
        assert_eq!(parse_version_txt("rclone v1.71/../x"), None);
        assert_eq!(parse_version_txt("nothing"), None);
        let h = "a".repeat(64);
        let sums = format!("-----BEGIN PGP SIGNED MESSAGE-----\n\n{h}  rclone-v1.71.2-windows-amd64.zip\n{}  other.zip\n", "b".repeat(64));
        assert_eq!(sum_for(&sums, "rclone-v1.71.2-windows-amd64.zip"), Some(h));
        assert_eq!(sum_for(&sums, "missing.zip"), None);
    }

    #[test]
    fn rclone_messages_get_a_plain_hint() {
        assert!(rclone_text("directory not found").starts_with("找不到"));
        assert!(rclone_text("something odd").starts_with("rclone："));
    }
}
