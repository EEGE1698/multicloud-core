//! 下載中心：擺渡任務（模仿 PikPak 的離線下載）。
//!
//! 貼上連結 → 排隊 → 解析 →（轉存）→ 下載 →（上傳 → 驗證）→ 完成，檔案出現在目的地。
//! 任務清單存在 `downloads.json`；程式關掉時沒做完的，下次開啟會接著做（下載到一半的部分留著，接著下載）。
//!
//! 檔案的規則跟其他地方一樣：不覆蓋（同名就兩個都留，新的加「(2)」），不刪除你的檔案。
//! - 本機目的地：下載在目的地裡的 `.mcm-partial-<任務>` 工作資料夾，做完才搬出來（同一顆硬碟，搬移只是改名）。
//! - 雲端目的地：下載在暫存資料夾，上傳、驗證之後暫存再保留一段時間（設定，預設 7 天，0＝驗證完就清掉）。
//! - 交給 PikPak／百度離線下載、百度轉存到百度：不經過這台電腦。

use crate::baidu::Baidu;
use crate::bt::{self, Bt};
use crate::fsops;
use crate::httpdl;
use crate::jobs::JobCtx;
use crate::links::{self, LinkKind};
use crate::loc::{display, fs_path, Loc};
use crate::rclone::Rclone;
use crate::remote;
use crate::sites::{self, Resolved};
use crate::tools::Tools;
use crate::xfer::{self, FileJob};
use crate::ytdlp::{self, MediaOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const CANCELLED: &str = "已取消";
/// 本機目的地裡的工作資料夾前綴（跟複製到一半的暫存檔同一個：窗格裡看不到、同步也不碰）。
pub use crate::fsops::PARTIAL_PREFIX;
/// 百度分享要送到別處時，先轉存到你百度裡的這個資料夾。
pub const BAIDU_STAGING: &str = "/mcm-擺渡";
const READY: &str = ".mcm-ready.json";
const TORRENT: &str = ".mcm-torrent";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Queued,
    Resolving,
    /// 轉存／交給雲端離線下載。
    Saving,
    Downloading,
    Uploading,
    Verifying,
    Done,
    Failed,
    Cancelled,
}

impl Stage {
    pub fn finished(self) -> bool {
        matches!(self, Stage::Done | Stage::Failed | Stage::Cancelled)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// 直接下載（含短網址、分享頁解析出來的網址）。
    Http,
    /// 影音網址，交給 yt-dlp。
    Media,
    /// 本機 BT。
    Bt,
    /// 交給 PikPak 離線下載（不經過這台電腦）。
    PikpakOffline,
    /// 交給百度離線下載（不經過這台電腦）。
    BaiduOffline,
    /// 百度分享轉存（到百度就結束；到別處再下載、上傳）。
    BaiduSave,
}

impl Route {
    pub fn label(self) -> &'static str {
        match self {
            Route::Http => "直接下載",
            Route::Media => "影音下載（yt-dlp）",
            Route::Bt => "BT 下載",
            Route::PikpakOffline => "PikPak 離線下載",
            Route::BaiduOffline => "百度離線下載",
            Route::BaiduSave => "百度轉存",
        }
    }
}

/// 下載到哪裡。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "to", rename_all = "snake_case")]
pub enum Dest {
    /// 本機或雲端帳號（rclone）。
    Place { loc: Loc },
    /// 你的百度網盤（經 BaiduPCS-Go）。
    Baidu { path: String },
}

impl Dest {
    pub fn display(&self) -> String {
        match self {
            Dest::Place { loc } => loc.display(),
            Dest::Baidu { path } => format!("百度網盤:{path}"),
        }
    }

    fn is_remote(&self) -> bool {
        matches!(self, Dest::Place { loc: Loc::Remote { .. } })
    }
}

/// 這次任務會經過哪些階段（介面畫進度點用）。
pub fn stages(route: Route, dest: &Dest) -> Vec<Stage> {
    let mut v = vec![Stage::Queued];
    match route {
        Route::PikpakOffline | Route::BaiduOffline => v.push(Stage::Saving),
        Route::BaiduSave if matches!(dest, Dest::Baidu { .. }) => v.push(Stage::Saving),
        Route::BaiduSave => v.extend([Stage::Saving, Stage::Downloading]),
        _ => v.extend([Stage::Resolving, Stage::Downloading]),
    }
    if dest.is_remote() && !matches!(route, Route::PikpakOffline) {
        v.extend([Stage::Uploading, Stage::Verifying]);
    }
    v.push(Stage::Done);
    v
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DlTask {
    pub id: String,
    pub url: String,
    /// 提取碼或頁面密碼。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    pub kind: LinkKind,
    pub route: Route,
    pub dest: Dest,
    #[serde(default)]
    pub media: MediaOptions,
    pub stage: Stage,
    #[serde(default)]
    pub title: Option<String>,
    /// 完成後在目的地的位置。
    #[serde(default)]
    pub files: Vec<String>,
    /// 錯誤或附註。
    #[serde(default)]
    pub message: Option<String>,
    pub created: i64,
    #[serde(default)]
    pub finished: Option<i64>,
    /// 最後知道的大小。
    #[serde(default)]
    pub bytes: u64,
    /// 雲端目的地的暫存資料夾（過了保留時間就清掉）。
    #[serde(default)]
    pub cache: Option<String>,
    /// 正在跑的背景工作（不存檔）。
    #[serde(skip)]
    pub job: Option<u64>,
}

/// 還沒有標題時給人看的名字：網址最後一段、磁力連結的 `dn`、或網站名稱。
pub fn name_hint(url: &str) -> String {
    let u = url.trim();
    if u.to_lowercase().starts_with("magnet:?") {
        let q = &u[8..];
        if let Some(dn) = q.split('&').find_map(|kv| kv.strip_prefix("dn=")) {
            let d = links::percent_decode(&dn.replace('+', " "));
            if !d.trim().is_empty() {
                return d;
            }
        }
        let hash: String = q
            .split('&')
            .find_map(|kv| kv.strip_prefix("xt=urn:btih:"))
            .unwrap_or("")
            .chars()
            .take(8)
            .collect();
        return format!("magnet {hash}");
    }
    links::last_segment(u)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| links::host_of(u))
        .unwrap_or_else(|| u.chars().take(60).collect())
}

impl DlTask {
    /// 標題（還沒有的話用網址猜的名字）。
    pub fn name(&self) -> String {
        self.title.clone().unwrap_or_else(|| name_hint(&self.url))
    }

    pub fn view(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        v["job"] = json!(self.job);
        v["name"] = json!(self.name());
        v["kind_label"] = json!(self.kind.label());
        v["route_label"] = json!(self.route.label());
        v["dest_text"] = json!(self.dest.display());
        v["stages"] = json!(stages(self.route, &self.dest));
        if let Some(o) = v.as_object_mut() {
            o.remove("password");
        }
        v["has_password"] = json!(self.password.is_some());
        v
    }
}

/// 下載任務清單（存檔）。
pub struct DownloadStore {
    path: PathBuf,
    tasks: Mutex<Vec<DlTask>>,
    seq: AtomicU64,
}

impl DownloadStore {
    /// 讀清單；上次沒做完的改回「排隊」（之後接著做）。
    pub fn open(config_dir: &Path) -> DownloadStore {
        let path = config_dir.join("downloads.json");
        let mut tasks: Vec<DlTask> = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for t in tasks.iter_mut() {
            if !t.stage.finished() {
                t.stage = Stage::Queued;
            }
        }
        DownloadStore {
            path,
            tasks: Mutex::new(tasks),
            seq: AtomicU64::new(0),
        }
    }

    fn save(&self, tasks: &[DlTask]) {
        let tmp = self.path.with_extension("json.tmp");
        if let Ok(b) = serde_json::to_vec_pretty(tasks) {
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }

    pub fn new_id(&self) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed) % 1000;
        format!("d{}{n:03}", crate::settings::now_secs())
    }

    pub fn list(&self) -> Vec<DlTask> {
        lock(&self.tasks).clone()
    }

    pub fn get(&self, id: &str) -> Option<DlTask> {
        lock(&self.tasks).iter().find(|t| t.id == id).cloned()
    }

    pub fn add(&self, new: Vec<DlTask>) {
        let mut g = lock(&self.tasks);
        g.extend(new);
        self.save(&g);
    }

    /// 改一個任務並存檔。
    pub fn update(&self, id: &str, f: impl FnOnce(&mut DlTask)) -> Option<DlTask> {
        let mut g = lock(&self.tasks);
        let t = g.iter_mut().find(|t| t.id == id)?;
        f(t);
        let out = t.clone();
        self.save(&g);
        Some(out)
    }

    pub fn remove(&self, id: &str) -> Option<DlTask> {
        let mut g = lock(&self.tasks);
        let i = g.iter().position(|t| t.id == id)?;
        let t = g.remove(i);
        self.save(&g);
        Some(t)
    }

    /// 排隊中、還沒開始的（先加的先做）。
    pub fn queued(&self) -> Vec<String> {
        lock(&self.tasks)
            .iter()
            .filter(|t| t.stage == Stage::Queued && t.job.is_none())
            .map(|t| t.id.clone())
            .collect()
    }

    pub fn active(&self) -> usize {
        lock(&self.tasks).iter().filter(|t| t.job.is_some()).count()
    }
}

/// 一行連結的預覽：是什麼、會怎麼做、有什麼問題。
#[derive(Serialize, Clone, Debug)]
pub struct Preview {
    pub url: String,
    pub password: Option<String>,
    pub kind: LinkKind,
    pub kind_label: &'static str,
    pub route: Option<Route>,
    pub route_label: Option<&'static str>,
    pub problem: Option<String>,
    pub note: Option<String>,
}

/// 依連結種類與目的地挑路線（最省的那條，見規劃書 §2.12）。`dest_kind`＝目的地雲端帳號的 rclone 類型。
pub fn plan_route(kind: LinkKind, dest: &Dest, dest_kind: Option<&str>) -> Result<Route, String> {
    let pikpak = dest_kind == Some("pikpak");
    let baidu = matches!(dest, Dest::Baidu { .. });
    let only_local = || "這種連結要先下載到這台電腦，不能直接存到百度：目的地改選本機或其他雲".to_string();
    Ok(match kind {
        LinkKind::Magnet if pikpak => Route::PikpakOffline,
        LinkKind::Magnet if baidu => Route::BaiduOffline,
        LinkKind::Magnet => Route::Bt,
        LinkKind::Torrent if baidu => return Err("百度離線下載不收種子檔網址：改貼磁力連結，或目的地改選本機或其他雲".into()),
        LinkKind::Torrent => Route::Bt,
        LinkKind::Direct if pikpak => Route::PikpakOffline,
        LinkKind::Direct if baidu => Route::BaiduOffline,
        LinkKind::Direct => Route::Http,
        LinkKind::BaiduShare => Route::BaiduSave,
        LinkKind::PikpakShare => {
            return Err("PikPak 分享沒辦法自動轉存（rclone 不支援）：按「開啟」在瀏覽器存到你的 PikPak".into())
        }
        LinkKind::Video if baidu => return Err(only_local()),
        LinkKind::Video => Route::Media,
        LinkKind::ShortLink | LinkKind::Gdrive | LinkKind::OneDrive | LinkKind::Page if baidu => return Err(only_local()),
        LinkKind::ShortLink | LinkKind::Gdrive | LinkKind::OneDrive | LinkKind::Page => Route::Http,
    })
}

/// 把貼上的文字拆成一行一個連結，分類、挑路線。同一個網址只留一次。
pub fn preview(text: &str, password: Option<&str>, dest: &Dest, dest_kind: Option<&str>, baidu_ready: bool) -> Vec<Preview> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((url, pw)) = links::split_line(line) else { continue };
        if !seen.insert(url.clone()) {
            continue;
        }
        let kind = links::classify(&url);
        let pw = pw.or_else(|| password.filter(|p| !p.trim().is_empty()).map(|p| p.trim().to_string()));
        let (route, mut problem) = match plan_route(kind, dest, dest_kind) {
            Ok(r) => (Some(r), None),
            Err(e) => (None, Some(e)),
        };
        if problem.is_none() && matches!(route, Some(Route::BaiduSave | Route::BaiduOffline)) && !baidu_ready {
            problem = Some("要先登入百度：下載中心 →「百度登入」（也要先在「工具」安裝 BaiduPCS-Go）".into());
        }
        let note = match (kind, route) {
            (LinkKind::Page, Some(_)) => Some("一般網頁：會試著找頁面裡的影音或檔案".to_string()),
            (LinkKind::BaiduShare, Some(_)) if pw.is_none() => Some("沒有提取碼：分享要提取碼的話會失敗".to_string()),
            (LinkKind::BaiduShare, Some(_)) if !matches!(dest, Dest::Baidu { .. }) => {
                Some(format!("會先轉存到你百度的 {BAIDU_STAGING}，再下載過來（百度一般帳號很慢）"))
            }
            (LinkKind::ShortLink, Some(_)) if pw.is_none() => Some("如果這個連結要密碼，填在「密碼」欄".to_string()),
            (_, Some(Route::PikpakOffline)) => Some("交給 PikPak 在雲端下載，不經過這台電腦".to_string()),
            (_, Some(Route::BaiduOffline)) => Some("交給百度在雲端下載，不經過這台電腦".to_string()),
            _ => None,
        };
        out.push(Preview {
            url,
            password: pw,
            kind,
            kind_label: kind.label(),
            route,
            route_label: route.map(|r| r.label()),
            problem,
            note,
        });
    }
    out
}

/// 跑任務需要的東西。
pub struct Env<'a> {
    pub rc: &'a Rclone,
    pub tools: &'a Tools,
    pub bt: &'a Bt,
    pub baidu: &'a Baidu,
    /// 雲端目的地的暫存資料夾的根。
    pub cache_root: &'a Path,
    /// 下載限速（位元組／秒，0＝不限）。
    pub down_rate: u64,
    /// 上傳時同時傳幾個檔案。
    pub workers: usize,
    pub stamp: String,
}

/// 做完的結果。
#[derive(Debug, Default)]
pub struct Outcome {
    pub title: Option<String>,
    pub files: Vec<String>,
    pub bytes: u64,
    pub note: Option<String>,
    pub cache: Option<String>,
}

/// 工作資料夾裡「已經下載好、還沒放到目的地」的紀錄（中斷後重試就不用重新下載）。
#[derive(Serialize, Deserialize, Default, Debug)]
struct Ready {
    title: Option<String>,
    items: Vec<String>,
    /// 已經放好的：名稱 → 目的地的位置。
    #[serde(default)]
    placed: BTreeMap<String, String>,
}

fn read_ready(work: &Path) -> Option<Ready> {
    serde_json::from_slice(&std::fs::read(work.join(READY)).ok()?).ok()
}

fn write_ready(work: &Path, r: &Ready) -> Result<(), String> {
    let b = serde_json::to_vec(r).map_err(|e| e.to_string())?;
    std::fs::write(work.join(READY), b).map_err(|e| crate::error::io_text(&e))
}

/// 這個任務的工作資料夾。
pub fn work_dir(task: &DlTask, cache_root: &Path) -> Option<PathBuf> {
    match &task.dest {
        Dest::Place { loc: Loc::Local { path } } if !path.is_empty() => {
            Some(fs_path(path).join(format!("{PARTIAL_PREFIX}{}", task.id)))
        }
        Dest::Place { .. } => Some(cache_root.join(&task.id)),
        Dest::Baidu { .. } => None,
    }
}

/// 工作資料夾第一層的下載結果（不含我們自己的紀錄檔與 `.part`）。
fn items_in(work: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(work)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with(".mcm-") && n != ".download.part" && !n.ends_with(".part") && !n.ends_with(".ytdl"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn total_size(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| total_size(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// 本機目的地：從工作資料夾搬出來（同名就兩個都留）。
fn place_local(work: &Path, dest: &Path, ready: &mut Ready) -> Result<(), String> {
    for name in ready.items.clone() {
        if ready.placed.contains_key(&name) {
            continue;
        }
        let src = work.join(&name);
        if std::fs::symlink_metadata(&src).is_err() {
            continue;
        }
        let mut target = dest.join(&name);
        let mut tries = 0;
        loop {
            if std::fs::symlink_metadata(&target).is_ok() {
                target = fsops::free_name(dest, &name);
            }
            match fsops::rename_no_replace(&src, &target) {
                Ok(()) => break,
                Err(fsops::RenameErr::Exists) if tries < 5 => tries += 1,
                Err(e) => return Err(format!("放不到目的地（{}）：{}", display(&target), e.text())),
            }
        }
        ready.placed.insert(name, display(&target));
        write_ready(work, ready)?;
    }
    Ok(())
}

fn walk_files(root: &Path, rel: &str, out: &mut Vec<(PathBuf, String, u64)>) {
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.is_dir() => {
            let mut kids: Vec<_> = std::fs::read_dir(root).map(|rd| rd.filter_map(|e| e.ok()).collect()).unwrap_or_default();
            kids.sort_by_key(|e| e.file_name());
            for e in kids {
                let n = e.file_name().to_string_lossy().into_owned();
                walk_files(&e.path(), &if rel.is_empty() { n.clone() } else { format!("{rel}/{n}") }, out);
            }
        }
        Ok(m) if m.is_file() => out.push((root.to_path_buf(), rel.to_string(), m.len())),
        _ => {}
    }
}

/// 雲端目的地：上傳（同名就兩個都留）、再一個一個確認大小。
fn place_remote(env: &Env, ctx: &JobCtx, work: &Path, rem: &str, dir: &str, ready: &mut Ready, set: &dyn Fn(Stage)) -> Result<(), String> {
    // 目的地還沒有這個資料夾也可以（上傳時會建）。
    let mut taken: HashSet<String> = match remote::stat(env.rc, rem, dir).map_err(|e| format!("看不到目的地：{}", e.message))? {
        None if !dir.is_empty() => HashSet::new(),
        Some(i) if !i.is_dir => return Err(format!("目的地不是資料夾：{rem}:{dir}")),
        _ => remote::list_items(env.rc, rem, dir, false)
            .map_err(|e| format!("看不到目的地：{}", e.message))?
            .into_iter()
            .map(|i| i.name)
            .collect(),
    };
    let mut jobs = Vec::new();
    let mut checks = Vec::new();
    let mut tops = Vec::new();
    for name in ready.items.clone() {
        if ready.placed.contains_key(&name) {
            continue;
        }
        let src = work.join(&name);
        if std::fs::symlink_metadata(&src).is_err() {
            continue;
        }
        let mut final_name = name.clone();
        if taken.contains(&final_name) {
            let (stem, ext) = match name.rfind('.') {
                Some(i) if i > 0 && !src.is_dir() => (&name[..i], &name[i..]),
                _ => (name.as_str(), ""),
            };
            final_name = (2u32..).map(|n| format!("{stem} ({n}){ext}")).find(|c| !taken.contains(c)).expect("有空名字");
        }
        taken.insert(final_name.clone());
        let top = remote::join(dir, &final_name);
        let mut files = Vec::new();
        walk_files(&src, "", &mut files);
        for (p, rel, size) in files {
            let dst = if rel.is_empty() { top.clone() } else { remote::join(&top, &rel) };
            jobs.push(FileJob {
                src: Loc::local(display(&p)),
                dst: Loc::Remote { remote: rem.to_string(), path: dst.clone() },
                size,
                replace: None,
            });
            checks.push((dst, size));
        }
        tops.push((name, top));
    }
    if jobs.is_empty() && tops.is_empty() {
        return Ok(());
    }
    set(Stage::Uploading);
    ctx.reset_progress();
    ctx.set_totals(jobs.len() as u64, jobs.iter().map(|j| j.size).sum());
    let (_, skipped) = xfer::run_file_jobs(env.rc, ctx, jobs, &env.stamp, env.workers)?;
    if skipped > 0 {
        let (errs, _) = ctx.errors();
        let first = errs.last().map(|e| format!("：{} {}", e.path, e.message)).unwrap_or_default();
        return Err(format!("{skipped} 個檔案沒有上傳成功{first}"));
    }
    set(Stage::Verifying);
    for (path, size) in &checks {
        if ctx.is_cancelled() {
            return Err(CANCELLED.into());
        }
        match remote::stat(env.rc, rem, path).map_err(|e| e.message)? {
            Some(i) if i.size.is_none_or(|s| s == *size) => {}
            Some(i) => {
                return Err(format!("上傳後大小不對：{rem}:{path}（本機 {size}，雲端 {}）", i.size.unwrap_or(0)));
            }
            None => return Err(format!("上傳後在雲端找不到：{rem}:{path}")),
        }
    }
    for (name, top) in tops {
        ready.placed.insert(name, format!("{rem}:{top}"));
    }
    write_ready(work, ready)?;
    Ok(())
}

/// 依路線下載到工作資料夾；回傳（標題，第一層的結果名稱）。
fn fetch_into(env: &Env, ctx: &JobCtx, task: &DlTask, work: &Path, set: &dyn Fn(Stage)) -> Result<(Option<String>, Vec<String>), String> {
    std::fs::create_dir_all(work).map_err(|e| format!("建不了工作資料夾 {}：{}", display(work), crate::error::io_text(&e)))?;
    let pw = task.password.as_deref();
    match task.route {
        Route::Http => {
            set(Stage::Resolving);
            ctx.set_message("解析連結…");
            match sites::resolve(task.kind, &task.url, pw)? {
                Resolved::File(f) => {
                    set(Stage::Downloading);
                    ctx.set_message("");
                    let p = httpdl::download(ctx, &f, work, env.down_rate)?;
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    Ok((Some(name.clone()), vec![name]))
                }
                Resolved::Media(u) => {
                    set(Stage::Downloading);
                    let o = ytdlp::run(env.tools, ctx, &u, work, &task.media, env.down_rate)?;
                    Ok((o.title, items_in(work)))
                }
            }
        }
        Route::Media => {
            set(Stage::Downloading);
            let o = ytdlp::run(env.tools, ctx, &task.url, work, &task.media, env.down_rate)?;
            Ok((o.title, items_in(work)))
        }
        Route::Bt => {
            set(Stage::Resolving);
            let saved = work.join(TORRENT);
            let src = match std::fs::read(&saved) {
                Ok(b) => bt::Source::Torrent(b),
                Err(_) if task.kind == LinkKind::Magnet => bt::Source::Magnet(task.url.clone()),
                Err(_) => bt::Source::Torrent(bt::fetch_torrent(&task.url)?),
            };
            let hints = bt::magnet_peers(&task.url);
            let meta = env.bt.resolve(ctx, &src, &hints)?;
            let _ = std::fs::write(&saved, &meta.torrent);
            set(Stage::Downloading);
            let name = httpdl::safe_name(&meta.name);
            let out = if meta.multi { work.join(&name) } else { work.to_path_buf() };
            env.bt.download(ctx, &meta, &out, &hints)?;
            let items = if meta.multi {
                vec![name]
            } else {
                meta.files.iter().map(|(n, _)| n.rsplit('/').next().unwrap_or(n).to_string()).collect()
            };
            Ok((Some(meta.name), items))
        }
        Route::BaiduSave => {
            set(Stage::Saving);
            let staging = format!("{BAIDU_STAGING}/{}", task.id);
            env.baidu.transfer(env.tools, ctx, &task.url, pw, &staging)?;
            set(Stage::Downloading);
            env.baidu.download(env.tools, ctx, &staging, work, env.down_rate)?;
            // BaiduPCS-Go 可能把整個任務資料夾放進來：只有一個同名資料夾就拿它裡面的東西。
            let items = items_in(work);
            if items.len() == 1 && items[0] == task.id && work.join(&task.id).is_dir() {
                let inner = work.join(&task.id);
                let kids = items_in(&inner);
                for k in &kids {
                    let _ = fsops::rename_no_replace(&inner.join(k), &work.join(k));
                }
                let _ = std::fs::remove_dir(&inner);
            }
            Ok((None, items_in(work)))
        }
        Route::PikpakOffline | Route::BaiduOffline => Err("這條路線不經過這台電腦".into()),
    }
}

/// 跑一個任務。`set` 在換階段時被叫（更新清單、通知介面）。
pub fn run_task(env: &Env, ctx: &JobCtx, task: &DlTask, set: &dyn Fn(Stage)) -> Result<Outcome, String> {
    // 不經過這台電腦的路線。
    match (&task.route, &task.dest) {
        (Route::PikpakOffline, Dest::Place { loc: Loc::Remote { remote: rem, path } }) => {
            set(Stage::Saving);
            let r = env
                .rc
                .rc(
                    "backend/command",
                    json!({"command": "addurl", "fs": remote::fs_at(rem, path), "arg": [links::download_url(&task.url)]}),
                )
                .map_err(|e| format!("PikPak 離線下載沒有成功：{}", e.message))?;
            let name = r["result"]["file_name"].as_str().or(r["result"]["name"].as_str()).map(str::to_string);
            return Ok(Outcome {
                title: name,
                note: Some(format!("已交給 PikPak 離線下載，完成後會出現在 {rem}:{path}（進度在 PikPak 看）")),
                ..Default::default()
            });
        }
        (Route::BaiduOffline, Dest::Baidu { path }) => {
            set(Stage::Saving);
            let msg = env.baidu.offline(env.tools, &links::download_url(&task.url), path)?;
            return Ok(Outcome {
                note: Some(format!("已交給百度離線下載，完成後會出現在你百度的 {path}。{msg}")),
                ..Default::default()
            });
        }
        (Route::BaiduSave, Dest::Baidu { path }) => {
            set(Stage::Saving);
            env.baidu.transfer(env.tools, ctx, &task.url, task.password.as_deref(), path)?;
            return Ok(Outcome {
                note: Some(format!("已轉存到你百度的 {path}")),
                ..Default::default()
            });
        }
        (Route::PikpakOffline | Route::BaiduOffline, _) => return Err("目的地跟路線對不起來（請重新加入這個連結）".into()),
        _ => {}
    }
    let Dest::Place { loc } = &task.dest else {
        return Err("這種連結不能直接存到百度".into());
    };
    let work = work_dir(task, env.cache_root).ok_or("目的地不能是「此電腦」")?;
    if let Loc::Local { path } = loc {
        let d = fs_path(path);
        if !d.is_dir() {
            std::fs::create_dir_all(&d).map_err(|e| format!("建不了目的地 {path}：{}", crate::error::io_text(&e)))?;
        }
    }
    // 已經下載好（上次放到一半中斷）：直接放。
    let mut ready = match read_ready(&work) {
        Some(r) => r,
        None => {
            let (title, items) = fetch_into(env, ctx, task, &work, set)?;
            let items: Vec<String> = items.into_iter().filter(|n| work.join(n).exists()).collect();
            if items.is_empty() {
                return Err("下載完了，但沒有拿到任何檔案".into());
            }
            let r = Ready { title, items, placed: BTreeMap::new() };
            write_ready(&work, &r)?;
            r
        }
    };
    let bytes: u64 = ready.items.iter().map(|n| total_size(&work.join(n))).sum();
    match loc {
        Loc::Local { path } => {
            place_local(&work, &fs_path(path), &mut ready)?;
            // 工作資料夾：只剩我們自己的紀錄與下載不完整的暫存，清掉後拿掉資料夾。
            for n in [READY, TORRENT, ".download.part"] {
                let _ = std::fs::remove_file(work.join(n));
            }
            let leftovers = std::fs::read_dir(&work).map(|rd| rd.count()).unwrap_or(0);
            let note = if leftovers == 0 {
                let _ = std::fs::remove_dir(&work);
                None
            } else {
                Some(format!("工作資料夾裡還有 {leftovers} 個沒用到的暫存檔：{}", display(&work)))
            };
            Ok(Outcome {
                title: ready.title.clone(),
                files: ready.items.iter().filter_map(|n| ready.placed.get(n).cloned()).collect(),
                bytes,
                note,
                cache: None,
            })
        }
        Loc::Remote { remote: rem, path } => {
            place_remote(env, ctx, &work, rem, path, &mut ready, set)?;
            let note = (task.route == Route::BaiduSave)
                .then(|| format!("轉存的副本留在你百度的 {BAIDU_STAGING}/{}（不會自動刪除）", task.id));
            Ok(Outcome {
                title: ready.title.clone(),
                files: ready.items.iter().filter_map(|n| ready.placed.get(n).cloned()).collect(),
                bytes,
                note,
                cache: Some(display(&work)),
            })
        }
    }
}

/// 清掉一個任務的暫存（雲端目的地的暫存資料夾、本機目的地沒做完的工作資料夾）。
/// 只認得我們自己建的資料夾名稱，別的不碰。
pub fn clean_work(task: &DlTask, cache_root: &Path) {
    let Some(w) = work_dir(task, cache_root) else { return };
    let name = w.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ours = (name == task.id && w.parent() == Some(cache_root)) || name == format!("{PARTIAL_PREFIX}{}", task.id);
    if ours && w.is_dir() {
        let _ = std::fs::remove_dir_all(&w);
    }
}

/// 過了保留時間的雲端暫存清掉；回傳清了哪些任務。
pub fn sweep_cache(store: &DownloadStore, cache_root: &Path, keep_hours: u64, now: i64) -> Vec<String> {
    let mut cleaned = Vec::new();
    let mut alive = HashSet::new();
    for t in store.list() {
        alive.insert(t.id.clone());
        if t.stage != Stage::Done || t.cache.is_none() {
            continue;
        }
        let due = t.finished.unwrap_or(now) + (keep_hours as i64) * 3600;
        if now >= due {
            clean_work(&t, cache_root);
            store.update(&t.id, |x| x.cache = None);
            cleaned.push(t.id.clone());
        }
    }
    // 清單裡已經沒有的任務留下的暫存（例如舊版程式留下的）：過了保留時間也清掉。
    if let Ok(rd) = std::fs::read_dir(cache_root) {
        for e in rd.filter_map(|e| e.ok()) {
            let n = e.file_name().to_string_lossy().into_owned();
            if alive.contains(&n) || !n.starts_with('d') || !n[1..].chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|d| d.as_secs() >= keep_hours * 3600);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(p: &str) -> Dest {
        Dest::Place { loc: Loc::local(p) }
    }

    #[test]
    fn routes_pick_the_cheapest_way() {
        let pk = Dest::Place {
            loc: Loc::Remote { remote: "pp".into(), path: "in".into() },
        };
        let bd = Dest::Baidu { path: "/x".into() };
        assert_eq!(plan_route(LinkKind::Magnet, &local("/d"), None), Ok(Route::Bt));
        assert_eq!(plan_route(LinkKind::Magnet, &pk, Some("pikpak")), Ok(Route::PikpakOffline));
        assert_eq!(plan_route(LinkKind::Magnet, &bd, None), Ok(Route::BaiduOffline));
        assert_eq!(plan_route(LinkKind::Direct, &pk, Some("pikpak")), Ok(Route::PikpakOffline));
        assert_eq!(plan_route(LinkKind::Direct, &pk, Some("drive")), Ok(Route::Http));
        assert_eq!(plan_route(LinkKind::Torrent, &pk, Some("pikpak")), Ok(Route::Bt));
        assert!(plan_route(LinkKind::Torrent, &bd, None).is_err());
        assert_eq!(plan_route(LinkKind::BaiduShare, &bd, None), Ok(Route::BaiduSave));
        assert_eq!(plan_route(LinkKind::BaiduShare, &local("/d"), None), Ok(Route::BaiduSave));
        assert!(plan_route(LinkKind::PikpakShare, &local("/d"), None).is_err());
        assert!(plan_route(LinkKind::Video, &bd, None).is_err());
        assert_eq!(plan_route(LinkKind::Video, &pk, Some("pikpak")), Ok(Route::Media));
        assert_eq!(plan_route(LinkKind::Page, &local("/d"), None), Ok(Route::Http));
    }

    #[test]
    fn preview_reads_lines_codes_and_problems() {
        let text = "https://pan.baidu.com/s/1Abc 提取碼: x1y2\n\nhttps://youtu.be/abc\nhttps://youtu.be/abc\n# 註解\nhttps://mypikpak.com/s/VN1\nnot a link";
        let v = preview(text, Some("pw"), &local("/d"), None, false);
        assert_eq!(v.len(), 3, "{v:?}");
        assert_eq!(v[0].kind, LinkKind::BaiduShare);
        assert_eq!(v[0].password.as_deref(), Some("x1y2"));
        assert!(v[0].problem.as_deref().unwrap().contains("登入百度"));
        assert_eq!(v[1].route, Some(Route::Media));
        assert_eq!(v[1].password.as_deref(), Some("pw"));
        assert!(v[2].problem.is_some() && v[2].route.is_none());
        let ok = preview("https://pan.baidu.com/s/1Abc?pwd=abcd", None, &local("/d"), None, true);
        assert!(ok[0].problem.is_none() && ok[0].note.as_deref().unwrap().contains(BAIDU_STAGING));
    }

    #[test]
    fn names_are_guessed_from_links() {
        assert_eq!(name_hint("https://e.com/a/%E5%A0%B1%E5%91%8A.pdf?x=1"), "報告.pdf");
        assert_eq!(name_hint("https://www.youtube.com/"), "youtube.com");
        assert_eq!(name_hint("magnet:?xt=urn:btih:0123456789abcdef&dn=My+Show"), "My Show");
        assert_eq!(name_hint("magnet:?xt=urn:btih:0123456789abcdef"), "magnet 01234567");
    }

    #[test]
    fn stages_follow_route_and_destination() {
        let r = Dest::Place {
            loc: Loc::Remote { remote: "g".into(), path: "".into() },
        };
        assert_eq!(
            stages(Route::Http, &local("/d")),
            vec![Stage::Queued, Stage::Resolving, Stage::Downloading, Stage::Done]
        );
        assert_eq!(
            stages(Route::Bt, &r),
            vec![Stage::Queued, Stage::Resolving, Stage::Downloading, Stage::Uploading, Stage::Verifying, Stage::Done]
        );
        assert_eq!(stages(Route::BaiduSave, &Dest::Baidu { path: "/".into() }), vec![Stage::Queued, Stage::Saving, Stage::Done]);
    }

    #[test]
    fn store_requeues_unfinished_tasks() {
        let d = tempfile::tempdir().unwrap();
        let s = DownloadStore::open(d.path());
        let mk = |id: &str, stage| DlTask {
            id: id.into(),
            url: "https://e/x.zip".into(),
            password: Some("p".into()),
            kind: LinkKind::Direct,
            route: Route::Http,
            dest: local("/d"),
            media: MediaOptions::default(),
            stage,
            title: None,
            files: vec![],
            message: None,
            created: 1,
            finished: None,
            bytes: 0,
            cache: None,
            job: Some(3),
        };
        s.add(vec![mk("a", Stage::Downloading), mk("b", Stage::Done), mk("c", Stage::Failed)]);
        let s2 = DownloadStore::open(d.path());
        let l = s2.list();
        assert_eq!(l[0].stage, Stage::Queued);
        assert_eq!(l[0].job, None);
        assert_eq!(l[1].stage, Stage::Done);
        assert_eq!(s2.queued(), vec!["a".to_string()]);
        assert!(l[0].view().get("password").is_none());
        assert_eq!(l[0].view()["has_password"], json!(true));
    }

    #[test]
    fn local_placement_keeps_both_and_resumes() {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("dl");
        let work = dest.join(".mcm-partial-d1");
        std::fs::create_dir_all(work.join("pack/sub")).unwrap();
        std::fs::write(work.join("a.txt"), b"new").unwrap();
        std::fs::write(work.join("pack/sub/x.bin"), b"x").unwrap();
        std::fs::write(dest.join("a.txt"), b"old").unwrap();
        let mut r = Ready {
            title: None,
            items: vec!["a.txt".into(), "pack".into()],
            placed: BTreeMap::new(),
        };
        write_ready(&work, &r).unwrap();
        place_local(&work, &dest, &mut r).unwrap();
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read(dest.join("a (2).txt")).unwrap(), b"new");
        assert!(dest.join("pack/sub/x.bin").is_file());
        assert_eq!(read_ready(&work).unwrap().placed.len(), 2);
        // 再跑一次不會重複放
        place_local(&work, &dest, &mut r).unwrap();
        assert!(!dest.join("a (3).txt").exists());
    }

    #[test]
    fn cleaning_only_touches_our_folders() {
        let d = tempfile::tempdir().unwrap();
        let cache = d.path().join("cache");
        std::fs::create_dir_all(cache.join("d100001")).unwrap();
        std::fs::write(cache.join("d100001/f"), b"x").unwrap();
        std::fs::create_dir_all(cache.join("keep-me")).unwrap();
        let s = DownloadStore::open(d.path());
        let mut t = DlTask {
            id: "d100001".into(),
            url: "u".into(),
            password: None,
            kind: LinkKind::Direct,
            route: Route::Http,
            dest: Dest::Place {
                loc: Loc::Remote { remote: "g".into(), path: "".into() },
            },
            media: MediaOptions::default(),
            stage: Stage::Done,
            title: None,
            files: vec![],
            message: None,
            created: 0,
            finished: Some(1000),
            bytes: 0,
            cache: Some("x".into()),
            job: None,
        };
        s.add(vec![t.clone()]);
        assert!(sweep_cache(&s, &cache, 1, 1000 + 1800).is_empty());
        assert_eq!(sweep_cache(&s, &cache, 1, 1000 + 3600), vec!["d100001".to_string()]);
        assert!(!cache.join("d100001").exists());
        assert!(cache.join("keep-me").exists());
        assert_eq!(s.get("d100001").unwrap().cache, None);
        // 本機目的地的工作資料夾
        let dl = d.path().join("dl");
        std::fs::create_dir_all(dl.join(".mcm-partial-d2")).unwrap();
        std::fs::write(dl.join("other.txt"), b"x").unwrap();
        t.id = "d2".into();
        t.dest = Dest::Place { loc: Loc::local(display(&dl)) };
        clean_work(&t, &cache);
        assert!(!dl.join(".mcm-partial-d2").exists());
        assert!(dl.join("other.txt").exists());
    }
}
