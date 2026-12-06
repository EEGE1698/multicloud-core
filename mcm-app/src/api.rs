//! 介面呼叫的所有指令都從這裡進來：`App::call("指令", 參數)` → JSON。
//! 視窗版（Tauri）與測試用的 HTTP 橋走同一個入口，兩邊的行為一定一樣。

mod dl;

use crate::accounts::{self, Accounts};
use crate::baidu::Baidu;
use crate::bt::{Bt, BtConfig};
use crate::downloads::DownloadStore;
use crate::tools::Tools;
use crate::error::ApiError;
use crate::events::EventBus;
use crate::fsops;
use crate::jobs::{Answer, Choice, JobId, JobManager, JobMeta, Task};
use crate::loc::{display, fs_path, Loc};
use crate::ops::{self, ConflictPolicy};
use crate::pairs::PairStore;
use crate::oneway::{Rules, SyncMode};
use crate::pairs::{NewPair, PairPatch, PairRec, RunSummary};
use crate::places;
use crate::schedule::{Schedule, REALTIME_SETTLE_SECS};
use crate::watch::Watcher;
use crate::rclone::{Rclone, DOWNLOAD_BASE};
use crate::remote;
use crate::settings::{now_secs, SettingsStore};
use crate::xfer;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 背景工作。存起來是為了「重試」。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum JobSpec {
    Copy {
        sources: Vec<Loc>,
        dest: Loc,
        #[serde(default)]
        conflict: ConflictPolicy,
    },
    Move {
        sources: Vec<Loc>,
        dest: Loc,
        #[serde(default)]
        conflict: ConflictPolicy,
    },
    Recycle {
        sources: Vec<Loc>,
    },
    Restore {
        sources: Vec<Loc>,
        #[serde(default)]
        conflict: ConflictPolicy,
    },
    Sync {
        pair: String,
        #[serde(default)]
        apply: bool,
        #[serde(default)]
        approve: bool,
        /// 誰叫它跑的：manual（空白）／schedule／after／realtime。
        #[serde(default)]
        trigger: String,
    },
    /// 雲端檔案：下載到暫存資料夾再打開。
    Open {
        source: Loc,
    },
    /// 下載中心的一個任務。
    Download {
        task: String,
    },
}

#[derive(Clone, Debug)]
pub struct AppOptions {
    /// 設定、我的最愛、同步清單、雲端帳號放這裡。
    pub config_dir: PathBuf,
    /// 同步紀錄的根（`None`＝跟命令列同一個預設位置，同一組共用紀錄）。
    pub state_base: Option<PathBuf>,
    /// rclone 官方下載站（測試時換成本機的假站）。
    pub rclone_download_base: String,
    /// 也到程式旁邊與 PATH 找 rclone（測試時關掉，模擬沒有 rclone）。
    pub rclone_search_path: bool,
    /// 開排程（背景每幾秒看一次該跑的同步）。測試可以關掉，改用 [`App::tick`] 手動推進。
    pub scheduler: bool,
    /// 外部工具（yt-dlp、FFmpeg…）的 GitHub API 位址（測試時換成本機的假站）。
    pub tools_api_base: String,
    /// BT 的網路設定（測試時只連本機）。
    pub bt: BtConfig,
}

impl AppOptions {
    pub fn new(config_dir: PathBuf, state_base: Option<PathBuf>) -> AppOptions {
        AppOptions {
            config_dir,
            state_base,
            rclone_download_base: DOWNLOAD_BASE.into(),
            rclone_search_path: true,
            scheduler: true,
            tools_api_base: "https://api.github.com".into(),
            bt: BtConfig::default(),
        }
    }

    /// 正式使用的位置：Windows 是 `%APPDATA%\mcm`。
    pub fn default_paths() -> AppOptions {
        let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        AppOptions::new(base.join("mcm"), None)
    }
}

struct Core {
    settings: SettingsStore,
    events: EventBus,
    jobs: JobManager,
    pairs: PairStore,
    specs: Mutex<HashMap<JobId, JobSpec>>,
    rclone: Arc<Rclone>,
    accounts: Accounts,
    /// 雲端檔案「開啟」時下載到這裡。
    open_cache: PathBuf,
    download_base: String,
    watcher: Watcher,
    downloads: DownloadStore,
    tools: Tools,
    bt: Bt,
    baidu: Baidu,
    /// 下載到雲端時的本機暫存。
    dl_cache: PathBuf,
    /// 開始下載任務時一次只有一個在挑（免得同一個任務被開兩次）。
    dl_pump: Mutex<()>,
    /// 上次清下載暫存的時間。
    dl_swept: Mutex<i64>,
    /// 正在結束程式（被取消的下載任務下次開啟接著做，不算你取消的）。
    quitting: std::sync::atomic::AtomicBool,
}

/// 使用者打的位置：「帳號:路徑」＝雲端（帳號名稱至少兩個字，不會跟 C: 這種磁碟機代號混淆），其他是本機路徑。
fn parse_place(core: &Core, input: &str) -> Result<Loc, ApiError> {
    match remote_place(core, input) {
        Some(l) => Ok(l),
        None => Ok(Loc::local(resolve_input(input)?)),
    }
}

fn remote_place(core: &Core, input: &str) -> Option<Loc> {
    let t = input.trim().trim_matches('"');
    let (name, rest) = t.split_once(':')?;
    (name.chars().count() >= 2 && core.rclone.remotes().iter().any(|(n, _)| n == name)).then(|| Loc::Remote {
        remote: name.to_string(),
        path: clean_remote_path(rest),
    })
}

/// 同步的一邊：跟 [`parse_place`] 一樣，但本機路徑不檢查存不存在（之後 `ready_side` 會檢查或建立）。
fn parse_side(core: &Core, input: &str) -> Loc {
    remote_place(core, input).unwrap_or_else(|| Loc::local(expand_input(input)))
}

/// 一組同步給介面看的樣子（加上排程說明）。
fn pair_view(r: &PairRec) -> Value {
    let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
    v["a_loc"] = serde_json::to_value(r.loc_a()).unwrap_or(Value::Null);
    v["b_loc"] = serde_json::to_value(r.loc_b()).unwrap_or(Value::Null);
    v["mode_label"] = json!(r.mode.label());
    v["schedule_text"] = json!(r.schedule.describe());
    v
}

fn is_remote(l: &Loc) -> bool {
    matches!(l, Loc::Remote { .. })
}

/// 雲端路徑正規化：去掉頭尾與重複的 `/`。
fn clean_remote_path(p: &str) -> String {
    p.split(['/', '\\'])
        .filter(|c| !c.is_empty() && *c != ".")
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Clone)]
pub struct App {
    core: Arc<Core>,
}

fn args<T: DeserializeOwned>(v: Value) -> Result<T, ApiError> {
    serde_json::from_value(v).map_err(|e| ApiError::bad_args(format!("參數不對：{e}")))
}

fn ok<T: Serialize>(v: T) -> Result<Value, ApiError> {
    serde_json::to_value(v).map_err(|e| ApiError::internal(e.to_string()))
}

#[derive(Deserialize)]
struct LocArg {
    loc: Loc,
}

#[derive(Deserialize)]
struct IdArg {
    id: JobId,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct PairIdArg {
    id: String,
}

fn stamp_now() -> String {
    mcm::localfs::utc_stamp(now_secs())
}

fn short(loc: &Loc) -> String {
    loc.display()
}

/// 介面輸入的路徑：`C:` → `C:\`，`~` → 家目錄，`%USERPROFILE%` 之類的環境變數展開，最後正規化。
fn resolve_input(input: &str) -> Result<String, ApiError> {
    let s = expand_input(input);
    if s.is_empty() {
        return Ok(String::new());
    }
    let c =
        std::fs::canonicalize(fs_path(&s)).map_err(|e| ApiError::io("找不到這個位置", &s, &e))?;
    Ok(display(&c))
}

/// 展開 `~`、`%變數%`、`D:` → `D:\`（不檢查存不存在）。
fn expand_input(input: &str) -> String {
    let mut s = input.trim().trim_matches('"').to_string();
    if s.is_empty() {
        return s;
    }
    if let Some(rest) = s.strip_prefix('~') {
        if let Some(home) = dirs::home_dir() {
            s = format!("{}{rest}", display(&home));
        }
    }
    // %VAR%
    while let Some(i) = s.find('%') {
        let Some(j) = s[i + 1..].find('%') else { break };
        let name = &s[i + 1..i + 1 + j];
        match std::env::var(name) {
            Ok(v) if !name.is_empty() => s = format!("{}{v}{}", &s[..i], &s[i + 2 + j..]),
            _ => break,
        }
    }
    let b = s.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        s.push('\\');
    }
    s
}

fn open_external(path: &str, reveal: bool) -> Result<(), ApiError> {
    use std::process::Command;
    if path.is_empty() {
        return Err(ApiError::bad_args("沒有路徑"));
    }
    let spawn = |r: std::io::Result<std::process::Child>| {
        r.map(|_| ())
            .map_err(|e| ApiError::new("open_failed", format!("打不開：{e}")))
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if reveal {
            spawn(
                Command::new("explorer.exe")
                    .raw_arg(format!("/select,\"{path}\""))
                    .spawn(),
            )
        } else {
            spawn(
                Command::new("explorer.exe")
                    .raw_arg(format!("\"{path}\""))
                    .spawn(),
            )
        }
    }
    #[cfg(not(windows))]
    {
        let target = if reveal {
            std::path::Path::new(path)
                .parent()
                .map(display)
                .unwrap_or_else(|| path.to_string())
        } else {
            path.to_string()
        };
        spawn(Command::new("xdg-open").arg(target).spawn())
    }
}

/// 登入 Windows 時自動在背景啟動（寫進目前使用者的「執行」登錄機碼；關掉就拿掉那一筆）。
#[cfg(windows)]
fn set_autostart(on: bool) -> Result<(), String> {
    use std::process::Command;
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    let mut cmd = Command::new("reg");
    if on {
        let exe = std::env::current_exe().map_err(|e| format!("找不到程式本身的位置：{e}"))?;
        cmd.args(["add", KEY, "/v", "mcm", "/t", "REG_SZ", "/d", &format!("\"{}\" --tray", exe.display()), "/f"]);
    } else {
        cmd.args(["delete", KEY, "/v", "mcm", "/f"]);
    }
    crate::rclone::hide_window(&mut cmd);
    let out = cmd.output().map_err(|e| format!("改不了開機啟動：{e}"))?;
    if out.status.success() || !on {
        Ok(())
    } else {
        Err(format!("改不了開機啟動：{}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

#[cfg(not(windows))]
fn set_autostart(on: bool) -> Result<(), String> {
    if on {
        Err("開機自動啟動只支援 Windows".into())
    } else {
        Ok(())
    }
}

/// 用預設瀏覽器打開網址（只接受 http／https，登入網址用）。
fn open_url(url: &str) -> Result<(), ApiError> {
    use std::process::Command;
    let ok = (url.starts_with("http://") || url.starts_with("https://"))
        && !url.chars().any(|c| c.is_whitespace() || c == '"' || c == '<' || c == '>' || c.is_control());
    if !ok {
        return Err(ApiError::bad_args("只能打開 http／https 網址"));
    }
    #[cfg(windows)]
    let r = Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(not(windows))]
    let r = Command::new("xdg-open").arg(url).spawn();
    r.map(|_| ())
        .map_err(|e| ApiError::new("open_failed", format!("打不開瀏覽器：{e}")))
}

impl App {
    pub fn new(opts: AppOptions) -> Result<App, String> {
        std::fs::create_dir_all(&opts.config_dir)
            .map_err(|e| format!("建不了設定資料夾 {}：{e}", display(&opts.config_dir)))?;
        let settings = SettingsStore::open(&opts.config_dir);
        let events = EventBus::new();
        let jobs = JobManager::new(events.clone(), settings.get().max_jobs);
        let pairs = PairStore::open(&opts.config_dir, opts.state_base.clone());
        let rclone = Arc::new(Rclone::new(opts.config_dir.join("rclone"), opts.rclone_search_path));
        rclone.set_bwlimit(settings.get().rclone_rate());
        let accounts = Accounts::open(&opts.config_dir);
        let scheduler = opts.scheduler;
        let tools = Tools::new(opts.config_dir.join("tools"), opts.rclone_search_path, opts.tools_api_base.clone());
        let bt = Bt::new(opts.config_dir.join("bt"), opts.bt.clone());
        bt.set_limits(settings.get().down_bps(), settings.get().up_bps());
        let app = App {
            core: Arc::new(Core {
                settings,
                events,
                jobs,
                pairs,
                specs: Mutex::new(HashMap::new()),
                rclone,
                accounts,
                open_cache: std::env::temp_dir().join("mcm-open"),
                download_base: opts.rclone_download_base,
                watcher: Watcher::new(),
                downloads: DownloadStore::open(&opts.config_dir),
                tools,
                bt,
                baidu: Baidu::new(opts.config_dir.join("baidupcs")),
                dl_cache: opts.config_dir.join("download-cache"),
                dl_pump: Mutex::new(()),
                dl_swept: Mutex::new(0),
                quitting: std::sync::atomic::AtomicBool::new(false),
            }),
        };
        app.core.pairs.catch_up(now_secs());
        app.core.watcher.refresh(&app.core.pairs.list());
        // 上次沒做完的下載接著做。
        app.dl_pump();
        if scheduler {
            let weak = Arc::downgrade(&app.core);
            std::thread::Builder::new()
                .name("mcm-scheduler".into())
                .spawn(move || loop {
                    std::thread::sleep(Duration::from_secs(5));
                    let Some(core) = weak.upgrade() else { break };
                    App { core }.tick(now_secs());
                })
                .ok();
        }
        Ok(app)
    }

    pub fn events(&self) -> &EventBus {
        &self.core.events
    }

    pub fn jobs(&self) -> &JobManager {
        &self.core.jobs
    }

    /// 還有沒結束的工作嗎。
    pub fn busy(&self) -> bool {
        self.core.jobs.busy()
    }

    pub fn close_to_tray(&self) -> bool {
        self.core.settings.get().close_to_tray
    }

    pub fn shutdown(&self, wait: Duration) {
        self.core.quitting.store(true, std::sync::atomic::Ordering::Release);
        self.core.jobs.shutdown(wait);
        self.core.bt.stop();
        self.core.rclone.stop();
    }

    /// 有沒有會自動跑的同步（關視窗時決定要不要留在系統匣）。
    pub fn has_schedules(&self) -> bool {
        self.core
            .pairs
            .list()
            .iter()
            .any(|r| !r.paused && r.schedule != Schedule::Manual)
    }

    /// 排程推進一步：到時間的同步、即時同步（本機資料夾有變動、已經安靜一陣子）。背景每 5 秒叫一次。
    pub fn tick(&self, now: i64) {
        let core = &self.core;
        if core.jobs.is_shut_down() {
            return;
        }
        self.dl_tick(now);
        for id in core.pairs.due(now) {
            core.pairs.advance(&id, now);
            let _ = self.start(JobSpec::Sync {
                pair: id.clone(),
                apply: true,
                approve: false,
                trigger: "schedule".into(),
            });
        }
        for id in core.watcher.settled(now, REALTIME_SETTLE_SECS) {
            if core.pairs.is_running(&id) {
                continue;
            }
            if let Some(rec) = core.pairs.get(&id) {
                if rec.paused || rec.schedule != Schedule::Realtime {
                    continue;
                }
                core.pairs.advance(&id, now);
                let _ = self.start(JobSpec::Sync {
                    pair: id.clone(),
                    apply: true,
                    approve: false,
                    trigger: "realtime".into(),
                });
            }
        }
    }

    /// 同步的一邊：本機＝存在的資料夾（`create`＝不存在就建）；雲端＝確認是資料夾（`create`＝不存在就建）。
    fn ready_side(&self, loc: Loc, label: &str, create: bool) -> Result<Loc, ApiError> {
        match loc {
            Loc::Local { path } => {
                if path.is_empty() {
                    return Err(ApiError::new("bad_pair", format!("{label} 不能是「此電腦」")));
                }
                let p = fs_path(&path);
                if create && !p.exists() {
                    std::fs::create_dir_all(&p).map_err(|e| ApiError::io(&format!("建不了 {label}"), &path, &e))?;
                }
                let c = mcm::pairsetup::canonical_dir(&path, label).map_err(|e| ApiError::new("bad_pair", e.message()))?;
                Ok(Loc::local(display(&c)))
            }
            Loc::Remote { remote, path } => {
                let rc = &self.core.rclone;
                match remote::stat(rc, &remote, &path)? {
                    Some(i) if i.is_dir => {}
                    Some(_) => return Err(ApiError::new("bad_pair", format!("{label} 不是資料夾：{remote}:{path}"))),
                    None if create => {
                        rc.rc("operations/mkdir", json!({"fs": remote::fs_of(&remote), "remote": path}))?;
                    }
                    None => return Err(ApiError::new("bad_pair", format!("找不到 {label}：{remote}:{path}"))),
                }
                Ok(Loc::Remote { remote, path })
            }
        }
    }

    /// 一組同步跑完：通知、接在它後面的那幾組。
    fn after_sync(&self, id: &str, trigger: &str, apply: bool, r: &Result<RunSummary, String>) {
        let core = &self.core;
        let rec = core.pairs.get(id);
        let name = rec
            .as_ref()
            .map(|r| format!("{} {} {}", r.a, if r.mode == SyncMode::TwoWay { "⇄" } else { "→" }, r.b))
            .unwrap_or_else(|| id.to_string());
        let status = match r {
            Ok(s) => s.status.clone(),
            Err(_) => "failed".into(),
        };
        let bad = !matches!(status.as_str(), "done" | "in_sync");
        let pref = core.settings.get().notify;
        if trigger != "manual" && apply && (pref == "always" || (pref == "problems" && bad)) {
            let body = match r {
                Ok(s) if s.status == "halted" => "保險絲跳了：這一輪沒有動任何東西，請打開同步頁確認".to_string(),
                Ok(s) if !s.failures.is_empty() => format!("{} 個項目沒做成", s.failures.len()),
                Ok(s) if !s.problems.is_empty() => format!("{} 個待處理問題", s.problems.len()),
                Ok(s) if s.status == "aborted" => s.message.clone().unwrap_or_default(),
                Ok(s) => {
                    let n: usize = s.groups.iter().map(|g| g.count).sum();
                    if n == 0 { "已經一致".into() } else { format!("完成 {n} 項") }
                }
                Err(m) => m.clone(),
            };
            core.events.emit(
                "notify",
                json!({"title": format!("同步：{name}"), "body": body, "level": if bad { "warn" } else { "ok" }}),
            );
        }
        // 接在後面的：這一組沒有出錯停下才接著跑。
        if apply && !matches!(status.as_str(), "failed" | "aborted" | "halted") {
            for f in core.pairs.followers(id) {
                let _ = self.start(JobSpec::Sync {
                    pair: f,
                    apply: true,
                    approve: false,
                    trigger: "after".into(),
                });
            }
        }
        core.watcher.quiet(id, now_secs() + 3);
    }

    /// 雲端傳輸同時傳幾個檔案：設定值，再套上牽涉到的帳號各自的上限。
    fn cloud_workers(&self, locs: &[&Loc]) -> usize {
        let mut n = self.core.settings.get().cloud_transfers;
        for l in locs {
            if let Loc::Remote { remote, .. } = l {
                if let Some(cap) = self.core.accounts.max_transfers(&self.core.rclone, remote) {
                    n = n.min(cap);
                }
            }
        }
        n.max(1)
    }

    /// 開一個背景工作。
    pub fn start(&self, spec: JobSpec) -> Result<JobId, ApiError> {
        let core = self.core.clone();
        let verify = core.settings.get().verify_copies;
        let meta = match &spec {
            JobSpec::Copy { sources, dest, .. } | JobSpec::Move { sources, dest, .. } => {
                if sources.is_empty() {
                    return Err(ApiError::bad_args("沒有選任何項目"));
                }
                let is_move = matches!(spec, JobSpec::Move { .. });
                JobMeta {
                    kind: if is_move { "move" } else { "copy" }.into(),
                    title: format!(
                        "{}「{}」{}",
                        if is_move { "搬移" } else { "複製" },
                        sources[0].name(),
                        if sources.len() > 1 {
                            format!(" 等 {} 項", sources.len())
                        } else {
                            String::new()
                        }
                    ),
                    from: Some(short(&sources[0])),
                    to: Some(short(dest)),
                    items: sources.len(),
                    retryable: true,
                }
            }
            JobSpec::Recycle { sources } => {
                if sources.is_empty() {
                    return Err(ApiError::bad_args("沒有選任何項目"));
                }
                JobMeta {
                    kind: "recycle".into(),
                    title: format!("放進回收區「{}」", sources[0].name()),
                    from: Some(short(&sources[0])),
                    to: None,
                    items: sources.len(),
                    retryable: true,
                }
            }
            JobSpec::Restore { sources, .. } => {
                if sources.is_empty() {
                    return Err(ApiError::bad_args("沒有選任何項目"));
                }
                JobMeta {
                    kind: "restore".into(),
                    title: format!("從回收區還原「{}」", sources[0].name()),
                    from: Some(short(&sources[0])),
                    to: None,
                    items: sources.len(),
                    retryable: true,
                }
            }
            JobSpec::Open { source } => {
                if !is_remote(source) {
                    return Err(ApiError::bad_args("本機檔案直接開啟，不用下載"));
                }
                JobMeta {
                    kind: "open".into(),
                    title: format!("下載並開啟「{}」", source.name()),
                    from: Some(short(source)),
                    to: None,
                    items: 1,
                    retryable: true,
                }
            }
            JobSpec::Download { task } => self.dl_meta(task)?,
            JobSpec::Sync { pair, apply, .. } => {
                let rec = core
                    .pairs
                    .get(pair)
                    .ok_or_else(|| ApiError::new("not_found", "找不到這一組同步"))?;
                JobMeta {
                    kind: if *apply { "sync" } else { "preview" }.into(),
                    title: format!(
                        "{} {} {} {}（{}）",
                        if *apply { "同步" } else { "預覽" },
                        rec.a,
                        if rec.mode == SyncMode::TwoWay { "⇄" } else { "→" },
                        rec.b,
                        rec.mode.label()
                    ),
                    from: Some(rec.a.clone()),
                    to: Some(rec.b.clone()),
                    items: 1,
                    retryable: true,
                }
            }
        };
        // 雲端傳輸同時傳幾個檔案。
        let workers = match &spec {
            JobSpec::Copy { sources, dest, .. } | JobSpec::Move { sources, dest, .. } => {
                let mut all: Vec<&Loc> = sources.iter().collect();
                all.push(dest);
                self.cloud_workers(&all)
            }
            JobSpec::Sync { pair, .. } => match core.pairs.get(pair) {
                Some(r) => self.cloud_workers(&[&r.loc_a(), &r.loc_b()]),
                None => 1,
            },
            JobSpec::Download { task } => match core.downloads.get(task).map(|t| t.dest) {
                Some(crate::downloads::Dest::Place { loc }) => self.cloud_workers(&[&loc]),
                _ => 1,
            },
            _ => 1,
        };
        // 回收、還原：一次只處理同一個地方的項目（介面上一定是同一個窗格選的）。
        if let JobSpec::Recycle { sources } | JobSpec::Restore { sources, .. } = &spec {
            if sources.iter().any(is_remote) && !sources.iter().all(is_remote) {
                return Err(ApiError::bad_args("本機和雲端的項目要分開處理"));
            }
        }
        // 下載任務不排在檔案傳輸後面：下載中心自己控制同時幾個。
        let urgent = matches!(spec, JobSpec::Open { .. } | JobSpec::Download { .. });
        if let JobSpec::Download { task } = &spec {
            self.dl_claim(task)?;
        }
        let s2 = spec.clone();
        let task: Task = Box::new(move |ctx| {
            let stamp = stamp_now();
            let rc = &core.rclone;
            let r = match &s2 {
                JobSpec::Copy {
                    sources,
                    dest,
                    conflict,
                } => {
                    if is_remote(dest) || sources.iter().any(is_remote) {
                        xfer::transfer(rc, ctx, sources, dest, *conflict, false, &stamp, workers)
                    } else {
                        ops::transfer(ctx, sources, dest, *conflict, false, verify, &stamp)
                    }
                }
                JobSpec::Move {
                    sources,
                    dest,
                    conflict,
                } => {
                    if is_remote(dest) || sources.iter().any(is_remote) {
                        xfer::transfer(rc, ctx, sources, dest, *conflict, true, &stamp, workers)
                    } else {
                        ops::transfer(ctx, sources, dest, *conflict, true, true, &stamp)
                    }
                }
                JobSpec::Recycle { sources } => {
                    if sources.iter().any(is_remote) {
                        xfer::recycle_all(rc, ctx, sources, &stamp)
                    } else {
                        ops::recycle_all(ctx, sources, &stamp)
                    }
                }
                JobSpec::Restore { sources, conflict } => {
                    if sources.iter().any(is_remote) {
                        xfer::restore_all(rc, ctx, sources, *conflict, &stamp)
                    } else {
                        ops::restore_all(ctx, sources, *conflict, &stamp)
                    }
                }
                JobSpec::Open { source } => match source {
                    Loc::Remote { remote, path } => {
                        xfer::fetch_to_temp(rc, ctx, remote, path, &core.open_cache).and_then(|p| {
                            open_external(&display(&p), false).map_err(|e| e.message)?;
                            Ok(Some(json!({ "path": display(&p) })))
                        })
                    }
                    Loc::Local { .. } => Err("本機檔案直接開啟，不用下載".into()),
                },
                JobSpec::Download { task } => App { core: core.clone() }.dl_run(ctx, task, &stamp, workers),
                JobSpec::Sync {
                    pair,
                    apply,
                    approve,
                    trigger,
                } => {
                    let trig = if trigger.is_empty() { "manual" } else { trigger.as_str() };
                    let r = core.pairs.run(ctx, pair, *apply, *approve, rc, &stamp, workers);
                    core.pairs.log_run(pair, trig, *apply, &r);
                    core.events.emit("pairs", json!({ "changed": pair }));
                    App { core: core.clone() }.after_sync(pair, trig, *apply, &r);
                    if *apply {
                        core.events.emit("fs_changed", json!({}));
                    }
                    r.map(|s| Some(json!({ "pair": pair, "summary": s })))
                }
            };
            if matches!(
                s2,
                JobSpec::Copy { .. }
                    | JobSpec::Move { .. }
                    | JobSpec::Recycle { .. }
                    | JobSpec::Restore { .. }
            ) {
                core.events.emit("fs_changed", json!({}));
            }
            r
        });
        let id = if urgent {
            self.core.jobs.submit_urgent(meta, task)
        } else {
            self.core.jobs.submit(meta, task)
        };
        if let JobSpec::Download { task } = &spec {
            self.dl_claimed(task, id);
        }
        self.core
            .specs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, spec);
        Ok(id)
    }

    /// 所有指令的入口。
    pub fn call(&self, cmd: &str, a: Value) -> Result<Value, ApiError> {
        let core = &self.core;
        match cmd {
            "app_info" => ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "platform": std::env::consts::OS,
                "recycle_dir": fsops::RECYCLE_DIR,
            })),
            "places" => {
                let s = core.settings.get();
                ok(json!({
                    "drives": places::drives(),
                    "folders": places::folders(),
                    "favorites": s.favorites,
                    "accounts": core.accounts.list(&core.rclone),
                }))
            }
            "list" => {
                let LocArg { loc } = args(a)?;
                let hidden = core.settings.get().show_hidden;
                match &loc {
                    Loc::Local { path } => ok(fsops::list(path, hidden)?),
                    Loc::Remote { remote, path } => {
                        ok(remote::list(&core.rclone, remote, &clean_remote_path(path), hidden)?)
                    }
                }
            }
            "resolve_path" => {
                #[derive(Deserialize)]
                struct A {
                    input: String,
                }
                let A { input } = args(a)?;
                ok(json!({ "loc": parse_place(core, &input)? }))
            }
            "mkdir" => {
                #[derive(Deserialize)]
                struct A {
                    loc: Loc,
                    name: String,
                }
                let A { loc, name } = args(a)?;
                let made = match loc {
                    Loc::Local { path } => Loc::local(fsops::make_dir(&path, &name)?),
                    Loc::Remote { remote, path } => {
                        let p = remote::mkdir(&core.rclone, &remote, &clean_remote_path(&path), &name)?;
                        Loc::Remote { remote, path: p }
                    }
                };
                core.events.emit("fs_changed", json!({}));
                ok(json!({ "loc": made }))
            }
            "rename" => {
                #[derive(Deserialize)]
                struct A {
                    loc: Loc,
                    new_name: String,
                }
                let A { loc, new_name } = args(a)?;
                let renamed = match loc {
                    Loc::Local { path } => Loc::local(fsops::rename(&path, &new_name)?),
                    Loc::Remote { remote, path } => {
                        let p = remote::rename(&core.rclone, &remote, &clean_remote_path(&path), &new_name)?;
                        Loc::Remote { remote, path: p }
                    }
                };
                core.events.emit("fs_changed", json!({}));
                ok(json!({ "loc": renamed }))
            }
            "start" => {
                #[derive(Deserialize)]
                struct A {
                    spec: JobSpec,
                }
                let A { spec } = args(a)?;
                ok(json!({ "id": self.start(spec)? }))
            }
            "jobs" => ok(json!({ "jobs": core.jobs.list() })),
            "job_control" => {
                #[derive(Deserialize)]
                struct A {
                    id: JobId,
                    action: String,
                }
                let A { id, action } = args(a)?;
                let done = match action.as_str() {
                    "pause" => core.jobs.pause(id),
                    "resume" => core.jobs.resume(id),
                    "cancel" => core.jobs.cancel(id),
                    other => return Err(ApiError::bad_args(format!("不認得的動作：{other}"))),
                };
                ok(json!({ "ok": done }))
            }
            "job_answer" => {
                #[derive(Deserialize)]
                struct A {
                    id: JobId,
                    choice: Choice,
                    #[serde(default)]
                    apply_all: bool,
                }
                let A {
                    id,
                    choice,
                    apply_all,
                } = args(a)?;
                ok(json!({ "ok": core.jobs.answer(id, Answer { choice, apply_all }) }))
            }
            "jobs_pause_all" => {
                core.jobs.pause_all();
                ok(json!({}))
            }
            "jobs_resume_all" => {
                core.jobs.resume_all();
                ok(json!({}))
            }
            "jobs_clear" => ok(json!({ "removed": core.jobs.clear_finished() })),
            "retry" => {
                let IdArg { id } = args(a)?;
                let spec = core
                    .specs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| ApiError::new("not_found", "這個工作不能重試"))?;
                if let JobSpec::Download { task } = &spec {
                    return self.dl_call("dl_retry", json!({ "id": task })).unwrap_or_else(|| Err(ApiError::internal("dl_retry")));
                }
                ok(json!({ "id": self.start(spec)? }))
            }
            "settings_get" => ok(core.settings.get()),
            "settings_set" => {
                #[derive(Deserialize)]
                struct A {
                    patch: Value,
                }
                let A { patch } = args(a)?;
                let before = core.settings.get();
                let wanted = before.patched(&patch).map_err(|m| ApiError::new("bad_settings", m))?;
                if wanted.start_with_windows != before.start_with_windows {
                    set_autostart(wanted.start_with_windows).map_err(|m| ApiError::new("autostart", m))?;
                }
                let s = core
                    .settings
                    .update(|s| s.patched(&patch))
                    .map_err(|m| ApiError::new("bad_settings", m))?;
                core.jobs.set_max_running(s.max_jobs);
                core.rclone.set_bwlimit(s.rclone_rate());
                core.bt.set_limits(s.down_bps(), s.up_bps());
                if s.dl_concurrent != before.dl_concurrent {
                    self.dl_pump();
                }
                core.events
                    .emit("settings", serde_json::to_value(&s).unwrap_or_default());
                ok(s)
            }
            "favorite_add" | "favorite_remove" => {
                let LocArg { loc } = args(a)?;
                let add = cmd == "favorite_add";
                let s = core
                    .settings
                    .update(|s| {
                        let mut n = s.clone();
                        n.favorites.retain(|f| f != &loc);
                        if add {
                            n.favorites.push(loc.clone());
                        }
                        Ok(n)
                    })
                    .map_err(|m| ApiError::new("io", m))?;
                core.events.emit("places_changed", json!({}));
                ok(json!({ "favorites": s.favorites }))
            }
            "open" | "reveal" => {
                let LocArg { loc } = args(a)?;
                match loc {
                    Loc::Local { path } => {
                        open_external(&path, cmd == "reveal")?;
                        ok(json!({}))
                    }
                    Loc::Remote { .. } if cmd == "reveal" => Err(ApiError::bad_args(
                        "雲端項目不能在檔案總管中顯示；要的話先複製到本機",
                    )),
                    remote_loc => ok(json!({ "job": self.start(JobSpec::Open { source: remote_loc })? })),
                }
            }
            "open_url" => {
                #[derive(Deserialize)]
                struct A {
                    url: String,
                }
                let A { url } = args(a)?;
                open_url(&url)?;
                ok(json!({}))
            }
            "share_link" => {
                let LocArg { loc } = args(a)?;
                let Loc::Remote { remote, path } = loc else {
                    return Err(ApiError::bad_args("只有雲端項目可以取得分享連結"));
                };
                let v = core.rclone.rc(
                    "operations/publiclink",
                    json!({"fs": remote::fs_of(&remote), "remote": clean_remote_path(&path)}),
                )?;
                let url = v["url"]
                    .as_str()
                    .ok_or_else(|| ApiError::new("rclone", "這個雲端沒有給分享連結"))?;
                ok(json!({ "url": url }))
            }
            "services" => ok(json!({ "services": accounts::SERVICES })),
            "accounts" => ok(json!({ "accounts": core.accounts.list(&core.rclone) })),
            "rclone_status" => {
                let exe = core.rclone.exe();
                ok(json!({
                    "found": exe.is_some(),
                    "path": exe.as_deref().map(display),
                    "version": core.rclone.version(),
                }))
            }
            "rclone_download" => {
                if core.jobs.busy() {
                    return Err(ApiError::new(
                        "busy",
                        "還有工作在進行（rclone 換版本會中斷它們），等它們完成再下載",
                    ));
                }
                let c2 = core.clone();
                let task: Task = Box::new(move |ctx| {
                    ctx.set_running();
                    ctx.set_message("下載 rclone（官方站）…");
                    let token = ctx.cancel_token();
                    let mut last = 0u64;
                    let r = c2.rclone.download_latest(
                        &c2.download_base,
                        &mut |got, total| {
                            if let Some(t) = total {
                                if last == 0 {
                                    ctx.set_totals(1, t);
                                }
                            }
                            ctx.add_bytes(got - last);
                            last = got;
                        },
                        &|| token.is_cancelled(),
                    );
                    c2.events.emit("accounts", json!({}));
                    r.map(|(ver, path)| {
                        ctx.set_message(&format!("已安裝 rclone {ver}"));
                        Some(json!({"version": ver, "path": display(&path)}))
                    })
                });
                let id = core.jobs.submit_urgent(
                    JobMeta {
                        kind: "rclone".into(),
                        title: "下載 rclone".into(),
                        from: Some(core.download_base.clone()),
                        to: None,
                        items: 1,
                        retryable: false,
                    },
                    task,
                );
                ok(json!({ "id": id }))
            }
            "account_add" => {
                #[derive(Deserialize)]
                struct A {
                    name: String,
                    service: String,
                    #[serde(default)]
                    values: HashMap<String, String>,
                }
                let A { name, service, values } = args(a)?;
                let name = name.trim().to_string();
                crate::rclone::check_remote_name(&name).map_err(|m| ApiError::new("bad_name", m))?;
                if accounts::service(&service).is_none() {
                    return Err(ApiError::bad_args(format!("不認得的服務：{service}")));
                }
                if core.rclone.exe().is_none() {
                    return Err(ApiError::new(
                        "no_rclone",
                        "找不到 rclone。按「下載 rclone」，或把 rclone.exe 放到 mcm.exe 旁邊",
                    ));
                }
                let c2 = core.clone();
                let n2 = name.clone();
                let task: Task = Box::new(move |ctx| {
                    let r = c2.accounts.add(&c2.rclone, ctx, &n2, &service, &values);
                    c2.events.emit("accounts", json!({}));
                    r
                });
                let id = core.jobs.submit_urgent(
                    JobMeta {
                        kind: "login".into(),
                        title: format!("新增帳號「{name}」"),
                        from: Some(name.clone()),
                        to: None,
                        items: 1,
                        retryable: false,
                    },
                    task,
                );
                ok(json!({ "id": id }))
            }
            "account_remove" => {
                #[derive(Deserialize)]
                struct A {
                    name: String,
                }
                let A { name } = args(a)?;
                core.accounts.remove(&core.rclone, &name)?;
                core.events.emit("accounts", json!({}));
                ok(json!({}))
            }
            "pairs" => ok(json!({ "pairs": core.pairs.list().iter().map(pair_view).collect::<Vec<_>>() })),
            "pair_add" => {
                #[derive(Deserialize)]
                struct A {
                    a: String,
                    b: String,
                    #[serde(default)]
                    excludes: Vec<String>,
                    #[serde(default)]
                    mode: SyncMode,
                    #[serde(default)]
                    rules: Option<Rules>,
                    #[serde(default)]
                    schedule: Schedule,
                    #[serde(default = "default_true")]
                    catch_up: bool,
                }
                let A {
                    a: pa,
                    b: pb,
                    excludes,
                    mode,
                    rules,
                    schedule,
                    catch_up,
                } = args(a)?;
                let excludes: Vec<String> = excludes
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if pa.trim().is_empty() || pb.trim().is_empty() {
                    return Err(ApiError::new("bad_pair", "A 和 B 都要填"));
                }
                let mut la = parse_side(core, &pa);
                let mut lb = parse_side(core, &pb);
                // 雙向同步：有本機那一邊的話放在 A（Windows 檔名、路徑長度的檢查是對 A 做的）。
                if mode == SyncMode::TwoWay && is_remote(&la) && !is_remote(&lb) {
                    std::mem::swap(&mut la, &mut lb);
                }
                let la = self.ready_side(la, "A", false)?;
                // 單向同步的 B（目的地）不存在就建起來。
                let lb = self.ready_side(lb, "B", mode != SyncMode::TwoWay)?;
                let rec = core.pairs.add(NewPair {
                    a: la,
                    b: lb,
                    mode,
                    rules,
                    excludes,
                    schedule,
                    catch_up,
                })?;
                core.watcher.refresh(&core.pairs.list());
                core.events.emit("pairs", json!({ "changed": rec.id }));
                ok(pair_view(&rec))
            }
            "pair_update" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                    #[serde(flatten)]
                    patch: PairPatch,
                }
                let A { id, mut patch } = args(a)?;
                if let Some(x) = patch.excludes.take() {
                    patch.excludes = Some(x.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect());
                }
                let rec = core.pairs.update(&id, patch)?;
                core.watcher.refresh(&core.pairs.list());
                core.events.emit("pairs", json!({ "changed": id }));
                ok(pair_view(&rec))
            }
            "pair_log" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                    #[serde(default)]
                    limit: Option<usize>,
                }
                let A { id, limit } = args(a)?;
                ok(json!({ "entries": core.pairs.read_log(&id, limit.unwrap_or(100).min(1000)) }))
            }
            "pair_remove" => {
                let PairIdArg { id } = args(a)?;
                core.pairs.remove(&id)?;
                core.watcher.refresh(&core.pairs.list());
                core.events.emit("pairs", json!({ "changed": id }));
                ok(json!({}))
            }
            "pair_run" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                    #[serde(default)]
                    apply: bool,
                    #[serde(default)]
                    approve: bool,
                }
                let A { id, apply, approve } = args(a)?;
                ok(json!({ "id": self.start(JobSpec::Sync { pair: id, apply, approve, trigger: String::new() })? }))
            }
            "pair_resolve" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                    path: String,
                    choice: String,
                    #[serde(default)]
                    new_name: Option<String>,
                    #[serde(default)]
                    expect: Option<fsops::Stamp>,
                }
                let A {
                    id,
                    path,
                    choice,
                    new_name,
                    expect,
                } = args(a)?;
                let r = core.pairs.resolve(
                    &core.rclone,
                    &id,
                    &path,
                    &choice,
                    new_name.as_deref(),
                    expect,
                    &stamp_now(),
                )?;
                core.events.emit("fs_changed", json!({}));
                ok(r)
            }
            c if c.starts_with("dl_") || c.starts_with("tool") || c.starts_with("baidu_") || c == "pikpak_decompress" => {
                self.dl_call(c, a).unwrap_or_else(|| Err(ApiError::new("unknown_command", format!("不認得的指令：{c}"))))
            }
            "events_since" => {
                #[derive(Deserialize)]
                struct A {
                    after: u64,
                    #[serde(default)]
                    timeout_ms: u64,
                }
                let A { after, timeout_ms } = args(a)?;
                ok(core
                    .events
                    .wait_since(after, Duration::from_millis(timeout_ms.min(30_000))))
            }
            other => Err(ApiError::new(
                "unknown_command",
                format!("不認得的指令：{other}"),
            )),
        }
    }
}
