//! 跨位置傳輸：本機↔雲端、雲端↔雲端。實際搬資料交給 rclone（它會核對大小與雜湊），
//! 衝突詢問、回收、進度、取消、本機目的地的「不覆蓋放上」由這裡負責。
//!
//! 兩個階段：
//! 1. 規劃（一個一個來）：掃描來源、一次列出目的地現有的內容、遇到同名就問你，建好資料夾。
//! 2. 傳輸（同時傳好幾個）：照規劃的清單交給 rclone。
//!
//! 規則：
//! - 每一次複製、搬移都帶 rclone 的「不覆蓋」（`IgnoreExisting`）；途中目的地冒出同名檔案，rclone 會跳過，
//!   這裡把它回報成失敗，不當成傳好了。取代＝先把舊的搬進回收區，再放新的。
//! - 本機目的地先下載成 `.mcm-partial-*`，完成後用「不覆蓋」的方式換上正式名稱。
//! - 同一個帳號裡搬移：直接在雲端改名（不下載）。
//! - 搬移＝rclone 的搬移（複製成功、核對過才拿掉來源）；從不叫 rclone 刪除。
//! - 暫停：正在傳的檔案傳完才停（rclone 沒有暫停單一檔案的功能）。

use crate::fsops::{self, Stamp, PARTIAL_PREFIX};
use crate::jobs::{Choice, JobCtx, Question};
use crate::loc::{display, fs_path, Loc};
use crate::ops::ConflictPolicy;
use crate::rclone::{no_overwrite, rclone_text, Rclone};
use crate::remote;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const CANCELLED: &str = "已取消";
const APPEARED: &str = "目的地途中出現同名檔案，沒有覆蓋";

#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    Local(PathBuf),
    Remote { remote: String, path: String },
}

#[derive(Clone, Copy, Debug)]
struct Meta {
    size: Option<u64>,
    mtime: Option<i64>,
    is_dir: bool,
}

impl Meta {
    fn stamp(&self) -> Stamp {
        Stamp {
            size: self.size.unwrap_or(0),
            mtime: self.mtime,
        }
    }
}

impl End {
    fn of(loc: &Loc) -> Result<End, String> {
        match loc {
            Loc::Local { path } if path.is_empty() => Err("「此電腦」不能當成來源或目的地".into()),
            Loc::Local { path } => Ok(End::Local(fs_path(path))),
            Loc::Remote { remote, path } => Ok(End::Remote {
                remote: remote.clone(),
                path: path.clone(),
            }),
        }
    }

    fn join(&self, rel: &str) -> End {
        match self {
            End::Local(p) => {
                let mut q = p.clone();
                for c in rel.split('/').filter(|c| !c.is_empty()) {
                    q.push(c);
                }
                End::Local(q)
            }
            End::Remote { remote, path } => End::Remote {
                remote: remote.clone(),
                path: rel
                    .split('/')
                    .filter(|c| !c.is_empty())
                    .fold(path.clone(), |acc, c| remote::join(&acc, c)),
            },
        }
    }

    fn name(&self) -> String {
        match self {
            End::Local(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            End::Remote { path, .. } => remote::name_of(path).to_string(),
        }
    }

    fn parent(&self) -> Option<End> {
        match self {
            End::Local(p) => p.parent().map(|q| End::Local(q.to_path_buf())),
            End::Remote { path, .. } if path.is_empty() => None,
            End::Remote { remote, path } => Some(End::Remote {
                remote: remote.clone(),
                path: remote::parent_of(path).to_string(),
            }),
        }
    }

    fn display(&self) -> String {
        match self {
            End::Local(p) => display(p),
            End::Remote { remote, path } => format!("{remote}:{path}"),
        }
    }

    fn stat(&self, rc: &Rclone) -> Result<Option<Meta>, String> {
        match self {
            End::Local(p) => match fs::symlink_metadata(p) {
                Ok(m) => Ok(Some(local_meta(&m))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(crate::error::io_text(&e)),
            },
            End::Remote { remote, path } => remote::stat(rc, remote, path)
                .map(|o| o.map(|i| meta_of(&i)))
                .map_err(|e| e.message),
        }
    }

    /// rclone 的（fs, remote）：本機檔案用（上一層資料夾，檔名）。
    fn rc_pair(&self) -> (String, String) {
        match self {
            End::Local(p) => (
                p.parent().map(display).unwrap_or_default(),
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            End::Remote { remote, path } => (remote::fs_of(remote), path.clone()),
        }
    }

    fn same_remote(&self, other: &End) -> bool {
        matches!((self, other), (End::Remote { remote: a, .. }, End::Remote { remote: b, .. }) if a == b)
    }

    /// `other` 在這個位置裡面（或就是它）。
    fn contains(&self, other: &End) -> bool {
        match (self, other) {
            (End::Local(a), End::Local(b)) => b.starts_with(a),
            (End::Remote { remote: ra, path: pa }, End::Remote { remote: rb, path: pb }) => {
                ra == rb && (pa.is_empty() || pb == pa || pb.starts_with(&format!("{pa}/")))
            }
            _ => false,
        }
    }
}

fn local_meta(m: &fs::Metadata) -> Meta {
    Meta {
        size: m.is_file().then_some(m.len()),
        mtime: fsops::secs(m.modified()),
        is_dir: m.is_dir(),
    }
}

fn meta_of(i: &remote::Item) -> Meta {
    Meta {
        size: i.size,
        mtime: i.mtime,
        is_dir: i.is_dir,
    }
}

/// 雲端遞迴列表的路徑是相對於帳號根目錄；換成相對於 `base`。
fn rel_to(base: &str, p: &str) -> String {
    if base.is_empty() {
        p.to_string()
    } else {
        p.strip_prefix(&format!("{base}/")).unwrap_or(p).to_string()
    }
}

/// 資料夾裡現有的東西（`recurse`＝連子資料夾），相對路徑 → 狀態。
fn index_of(rc: &Rclone, ctx: &JobCtx, root: &End, recurse: bool) -> Result<HashMap<String, Meta>, String> {
    let mut out = HashMap::new();
    match root {
        End::Local(p) => {
            let mut stack = vec![(p.clone(), String::new())];
            while let Some((dir, rel)) = stack.pop() {
                if ctx.is_cancelled() {
                    return Err(CANCELLED.into());
                }
                let rd = match fs::read_dir(&dir) {
                    Ok(r) => r,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("讀不到 {}：{}", display(&dir), crate::error::io_text(&e))),
                };
                for ent in rd.flatten() {
                    let name = ent.file_name().to_string_lossy().into_owned();
                    let crel = remote::join(&rel, &name);
                    let Ok(m) = fs::symlink_metadata(ent.path()) else { continue };
                    let meta = local_meta(&m);
                    if meta.is_dir && recurse {
                        stack.push((ent.path(), crel.clone()));
                    }
                    out.insert(crel, meta);
                }
            }
        }
        End::Remote { remote, path } => {
            for it in remote::list_items(rc, remote, path, recurse).map_err(|e| e.message)? {
                out.insert(rel_to(path, &it.path), meta_of(&it));
            }
        }
    }
    Ok(out)
}

struct FileItem {
    rel: String,
    size: u64,
    mtime: Option<i64>,
}

/// 一個頂層來源展開後的內容（相對路徑用 `/`）。
struct Plan {
    src: End,
    is_dir: bool,
    dirs: Vec<String>,
    files: Vec<FileItem>,
    bytes: u64,
}

fn scan(rc: &Rclone, ctx: &JobCtx, src: &End) -> Result<Option<Plan>, String> {
    let Some(meta) = src.stat(rc)? else {
        ctx.error(&src.display(), "找不到（可能已經被移走）");
        return Ok(None);
    };
    let mut p = Plan {
        src: src.clone(),
        is_dir: meta.is_dir,
        dirs: Vec::new(),
        files: Vec::new(),
        bytes: 0,
    };
    if !meta.is_dir {
        let size = meta.size.unwrap_or(0);
        p.files.push(FileItem {
            rel: String::new(),
            size,
            mtime: meta.mtime,
        });
        p.bytes = size;
        return Ok(Some(p));
    }
    match src {
        End::Local(root) => {
            let mut stack = vec![(root.clone(), String::new())];
            while let Some((dir, rel)) = stack.pop() {
                if ctx.is_cancelled() {
                    return Err(CANCELLED.into());
                }
                let rd = match fs::read_dir(&dir) {
                    Ok(r) => r,
                    Err(e) => {
                        ctx.error(&display(&dir), &format!("讀不到這個資料夾：{}", crate::error::io_text(&e)));
                        continue;
                    }
                };
                for ent in rd.flatten() {
                    let name = ent.file_name().to_string_lossy().into_owned();
                    if name.starts_with(PARTIAL_PREFIX) {
                        continue;
                    }
                    let crel = remote::join(&rel, &name);
                    let Ok(ft) = ent.file_type() else { continue };
                    if ft.is_symlink() {
                        ctx.error(&display(&ent.path()), "符號連結／捷徑沒有處理");
                    } else if ft.is_dir() {
                        p.dirs.push(crel.clone());
                        stack.push((ent.path(), crel));
                    } else if ft.is_file() {
                        let m = ent.metadata().ok();
                        let size = m.as_ref().map(|m| m.len()).unwrap_or(0);
                        p.bytes += size;
                        p.files.push(FileItem {
                            rel: crel,
                            size,
                            mtime: m.and_then(|m| fsops::secs(m.modified())),
                        });
                    }
                }
            }
        }
        End::Remote { remote, path } => {
            for it in remote::list_items(rc, remote, path, true).map_err(|e| e.message)? {
                let rel = rel_to(path, &it.path);
                if it.is_dir {
                    p.dirs.push(rel);
                } else {
                    let size = it.size.unwrap_or(0);
                    p.bytes += size;
                    p.files.push(FileItem {
                        rel,
                        size,
                        mtime: it.mtime,
                    });
                }
            }
        }
    }
    p.dirs.sort();
    p.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(Some(p))
}

enum Decision {
    Write(End, Option<Stamp>),
    Skip,
}

/// 目的地 `target` 有東西（`tm`）時問你怎麼辦。`same`＝來源就是目的地（不能取代）。
#[allow(clippy::too_many_arguments)]
fn decide(
    rc: &Rclone,
    ctx: &JobCtx,
    policy: &mut ConflictPolicy,
    src: Option<Stamp>,
    tm: Option<Meta>,
    target: &End,
    same: bool,
    src_is_dir: bool,
) -> Result<Decision, String> {
    let Some(tm) = tm else {
        return Ok(Decision::Write(target.clone(), None));
    };
    let can_replace = !same && !src_is_dir && !tm.is_dir;
    let choice = match *policy {
        ConflictPolicy::Ask => {
            let a = ctx
                .ask(Question {
                    kind: "exists".into(),
                    path: target.display(),
                    name: target.name(),
                    src,
                    dst: Some(tm.stamp()),
                    dst_is_dir: tm.is_dir,
                    can_replace,
                })
                .map_err(|_| CANCELLED.to_string())?;
            if a.apply_all {
                *policy = match a.choice {
                    Choice::Replace => ConflictPolicy::Replace,
                    Choice::Skip => ConflictPolicy::Skip,
                    _ => ConflictPolicy::KeepBoth,
                };
            }
            a.choice
        }
        ConflictPolicy::Replace => Choice::Replace,
        ConflictPolicy::Skip => Choice::Skip,
        ConflictPolicy::KeepBoth => Choice::KeepBoth,
    };
    Ok(match choice {
        Choice::Replace if can_replace => Decision::Write(target.clone(), Some(tm.stamp())),
        Choice::Skip => Decision::Skip,
        Choice::Cancel => return Err(CANCELLED.into()),
        _ => Decision::Write(free_end(rc, target)?, None),
    })
}

fn free_end(rc: &Rclone, target: &End) -> Result<End, String> {
    match target {
        End::Local(p) => {
            let parent = p.parent().unwrap_or(Path::new(""));
            Ok(End::Local(fsops::free_name(parent, &target.name())))
        }
        End::Remote { remote, path } => Ok(End::Remote {
            remote: remote.clone(),
            path: remote::free_name(rc, remote, remote::parent_of(path), remote::name_of(path))
                .map_err(|e| e.message)?,
        }),
    }
}

fn recycle_end(rc: &Rclone, e: &End, stamp: &str) -> Result<(), String> {
    match e {
        End::Local(p) => fsops::recycle(p, stamp).map(|_| ()),
        End::Remote { remote, path } => remote::recycle(rc, remote, path, stamp)
            .map(|_| ())
            .map_err(|e| e.message),
    }
}

fn mkdir_end(rc: &Rclone, e: &End) -> Result<(), String> {
    match e {
        End::Local(p) => fs::create_dir_all(p).map_err(|er| crate::error::io_text(&er)),
        End::Remote { remote, path } => rc
            .rc("operations/mkdir", json!({"fs": remote::fs_of(remote), "remote": path}))
            .map(|_| ())
            .map_err(|e| e.message),
    }
}

/// 交給 rclone 傳一個檔案，等它做完；途中回報進度、可以取消。`counted`＝已經算進進度的位元組。
fn rc_file(
    rc: &Rclone,
    ctx: &JobCtx,
    src: &End,
    dst: &End,
    is_move: bool,
    size: u64,
    counted: &mut u64,
) -> Result<(), String> {
    let (sfs, sr) = src.rc_pair();
    let (dfs, dr) = dst.rc_pair();
    let group = remote::new_group(&format!("j{}", ctx.id()));
    let cmd = if is_move { "operations/movefile" } else { "operations/copyfile" };
    let params = json!({
        "srcFs": sfs, "srcRemote": sr, "dstFs": dfs, "dstRemote": dr,
        "_async": true, "_group": group, "_config": no_overwrite(),
    });
    let jobid = match rc.rc(cmd, params) {
        Ok(v) => v["jobid"].as_u64().ok_or("rclone 沒有回傳工作編號")?,
        Err(e) => return Err(e.message),
    };
    let mut stopped = false;
    let mut wait = Duration::from_millis(5);
    let r = loop {
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_millis(200));
        if ctx.is_cancelled() && !stopped {
            let _ = rc.rc("job/stop", json!({"jobid": jobid}));
            stopped = true;
        }
        let (b, _) = rc.group_counts(&group);
        let b = b.min(size);
        if b > *counted {
            ctx.add_bytes(b - *counted);
            *counted = b;
        }
        let js = match rc.rc("job/status", json!({"jobid": jobid})) {
            Ok(v) => v,
            Err(e) => break Err(e.message),
        };
        if !js["finished"].as_bool().unwrap_or(false) {
            continue;
        }
        if stopped {
            break Err(CANCELLED.into());
        }
        if !js["success"].as_bool().unwrap_or(false) {
            break Err(rclone_text(js["error"].as_str().unwrap_or("rclone 回報失敗")));
        }
        let (_, done) = rc.group_counts(&group);
        if done == 0 {
            break Err(APPEARED.into());
        }
        if size > *counted {
            ctx.add_bytes(size - *counted);
            *counted = size;
        }
        break Ok(());
    };
    rc.drop_group(&group);
    r
}

/// 規劃好的一個檔案。
struct Work {
    src: End,
    dst: End,
    size: u64,
    /// 取代：決定那一刻看到的目的地版本（之後被改過就不動）。
    replace: Option<Stamp>,
}

enum Outcome {
    Done,
    Skipped,
    Cancelled,
}

/// 刪掉自己的暫存檔（以及 rclone 用它的名字再加尾巴的半成品）。
fn drop_partials(tmp: &Path) {
    let _ = fs::remove_file(tmp);
    let (Some(dir), Some(name)) = (tmp.parent(), tmp.file_name()) else { return };
    let name = name.to_string_lossy().into_owned();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(&name) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

fn one_file(rc: &Rclone, ctx: &JobCtx, w: &Work, is_move: bool, stamp: &str) -> Outcome {
    ctx.set_current(&w.src.display());
    let mut counted = 0u64;
    let fail = |path: &str, m: &str, counted: u64| {
        ctx.error(path, m);
        ctx.add_bytes(w.size.saturating_sub(counted));
        ctx.file_done();
        Outcome::Skipped
    };
    if let Some(expect) = w.replace {
        match w.dst.stat(rc) {
            Ok(Some(m)) if !m.is_dir && m.stamp() == expect => {
                if let Err(m) = recycle_end(rc, &w.dst, stamp) {
                    return fail(&w.dst.display(), &format!("舊版放不進回收區，沒有取代：{m}"), 0);
                }
            }
            Ok(None) => {}
            Ok(Some(_)) => return fail(&w.dst.display(), "目的地在你決定取代之後又被改過，沒有取代", 0),
            Err(m) => return fail(&w.dst.display(), &m, 0),
        }
    }
    if let (End::Local(src), End::Local(dst)) = (&w.src, &w.dst) {
        // 本機到本機（單向同步會用到）：用程式自己的複製（暫存、核對、不覆蓋放上）。
        if let Some(parent) = dst.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                return fail(&display(dst), &crate::error::io_text(&e), 0);
            }
        }
        let got = std::cell::Cell::new(0u64);
        let mut progress = |n: u64| {
            ctx.add_bytes(n);
            got.set(got.get() + n);
        };
        let mut checkpoint = || ctx.checkpoint().is_ok();
        let mut status = |_: &str| {};
        let mut hooks = fsops::CopyHooks {
            progress: &mut progress,
            checkpoint: &mut checkpoint,
            status: &mut status,
        };
        let r = fsops::copy_file(src, dst, true, None, &mut hooks);
        if is_move && r.is_ok() {
            if let Err(e) = fs::remove_file(src) {
                ctx.error(&display(src), &format!("已複製並核對，但來源拿不掉：{}", crate::error::io_text(&e)));
            }
        }
        return match r {
            Ok(_) => {
                ctx.file_done();
                Outcome::Done
            }
            Err(fsops::CopyErr::Cancelled) => Outcome::Cancelled,
            Err(fsops::CopyErr::Failed(m)) => fail(&display(src), &m, got.get()),
        };
    }
    match &w.dst {
        End::Remote { .. } => match rc_file(rc, ctx, &w.src, &w.dst, is_move, w.size, &mut counted) {
            Ok(()) => {
                ctx.file_done();
                Outcome::Done
            }
            Err(m) if m == CANCELLED => Outcome::Cancelled,
            Err(m) if m == APPEARED => fail(&w.dst.display(), &m, counted),
            Err(m) => fail(&w.src.display(), &m, counted),
        },
        End::Local(final_path) => {
            let parent = final_path.parent().map(Path::to_path_buf).unwrap_or_default();
            if let Err(e) = fs::create_dir_all(&parent) {
                return fail(&display(final_path), &crate::error::io_text(&e), 0);
            }
            let tmp = parent.join(format!("{PARTIAL_PREFIX}{}", fsops::unique_suffix()));
            match rc_file(rc, ctx, &w.src, &End::Local(tmp.clone()), is_move, w.size, &mut counted) {
                Ok(()) => match fsops::rename_no_replace(&tmp, final_path) {
                    Ok(()) => {
                        ctx.file_done();
                        Outcome::Done
                    }
                    Err(fsops::RenameErr::Exists) => {
                        // 下載途中目的地出現同名檔案：不覆蓋，兩個都保留。
                        let alt = fsops::free_name(&parent, &End::Local(final_path.clone()).name());
                        match fsops::rename_no_replace(&tmp, &alt) {
                            Ok(()) => ctx.error(
                                &display(final_path),
                                &format!("下載途中目的地出現同名檔案，沒有覆蓋；新的存成 {}", display(&alt)),
                            ),
                            Err(e) => ctx.error(
                                &display(final_path),
                                &format!("放不上正式名稱（{}）；內容在 {}", e.text(), display(&tmp)),
                            ),
                        }
                        ctx.file_done();
                        Outcome::Done
                    }
                    Err(e) => {
                        let m = format!("放不上正式名稱（{}）；內容在 {}", e.text(), display(&tmp));
                        if is_move {
                            // 搬移時來源已經拿掉了：暫存檔就是唯一的一份，留著並告訴你在哪裡。
                            fail(&display(final_path), &m, counted)
                        } else {
                            drop_partials(&tmp);
                            fail(&display(final_path), &format!("放不上正式名稱（{}）", e.text()), counted)
                        }
                    }
                },
                Err(m) => {
                    if !is_move || w.src.stat(rc).ok().flatten().is_some() {
                        // 來源還在：暫存檔是我們自己的半成品，可以丟。
                        drop_partials(&tmp);
                    }
                    if m == CANCELLED {
                        return Outcome::Cancelled;
                    }
                    fail(&w.src.display(), &m, counted)
                }
            }
        }
    }
}

/// 搬完之後，來源裡已經空掉的資料夾（本機用 remove_dir、雲端用 rmdir，都只會移除空資料夾）。
fn remove_empty_dirs(rc: &Rclone, plan: &Plan) {
    let mut dirs: Vec<&String> = plan.dirs.iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    match &plan.src {
        End::Local(root) => {
            for d in dirs {
                if let End::Local(p) = End::Local(root.clone()).join(d) {
                    let _ = fs::remove_dir(p);
                }
            }
            let _ = fs::remove_dir(root);
        }
        End::Remote { remote, path } => {
            for d in dirs {
                let _ = rc.rc(
                    "operations/rmdir",
                    json!({"fs": remote::fs_of(remote), "remote": remote::join(path, d)}),
                );
            }
            let _ = rc.rc("operations/rmdir", json!({"fs": remote::fs_of(remote), "remote": path}));
        }
    }
}

struct Counts {
    done: AtomicU64,
    skipped: AtomicU64,
}

impl Counts {
    fn skip_plan(&self, ctx: &JobCtx, p: &Plan) {
        ctx.add_bytes(p.bytes);
        for _ in &p.files {
            ctx.file_done();
        }
        self.skipped
            .fetch_add(p.files.len().max(1) as u64, Ordering::Relaxed);
    }
}

/// 同時傳 `workers` 個檔案。回傳 false＝被取消。
fn run_works(rc: &Rclone, ctx: &JobCtx, works: Vec<Work>, is_move: bool, stamp: &str, workers: usize, n: &Counts) -> bool {
    let queue = Mutex::new(VecDeque::from(works));
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..workers.max(1) {
            s.spawn(|| loop {
                if cancelled.load(Ordering::Acquire) || ctx.checkpoint().is_err() {
                    cancelled.store(true, Ordering::Release);
                    break;
                }
                let Some(w) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front() else {
                    break;
                };
                match one_file(rc, ctx, &w, is_move, stamp) {
                    Outcome::Done => {
                        n.done.fetch_add(1, Ordering::Relaxed);
                    }
                    Outcome::Skipped => {
                        n.skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    Outcome::Cancelled => {
                        cancelled.store(true, Ordering::Release);
                        break;
                    }
                }
            });
        }
    });
    !cancelled.load(Ordering::Acquire)
}

/// 已經規劃好的一個檔案（單向同步用）：從 `src` 複製到 `dst`；`replace`＝目的地現在那一份（先進回收區）。
pub struct FileJob {
    pub src: Loc,
    pub dst: Loc,
    pub size: u64,
    pub replace: Option<Stamp>,
}

/// 照清單傳檔案（同時 `workers` 個）。回傳（完成，沒做成）；被取消回傳 `Err`。
pub fn run_file_jobs(
    rc: &Rclone,
    ctx: &JobCtx,
    jobs: Vec<FileJob>,
    stamp: &str,
    workers: usize,
) -> Result<(u64, u64), String> {
    let mut works = Vec::with_capacity(jobs.len());
    for j in jobs {
        works.push(Work {
            src: End::of(&j.src)?,
            dst: End::of(&j.dst)?,
            size: j.size,
            replace: j.replace,
        });
    }
    let n = Counts {
        done: AtomicU64::new(0),
        skipped: AtomicU64::new(0),
    };
    if !run_works(rc, ctx, works, false, stamp, workers, &n) {
        return Err(CANCELLED.into());
    }
    Ok((n.done.load(Ordering::Relaxed), n.skipped.load(Ordering::Relaxed)))
}

/// 複製或搬移（至少一邊是雲端）。`workers`＝同時傳幾個檔案。
#[allow(clippy::too_many_arguments)]
pub fn transfer(
    rc: &Rclone,
    ctx: &JobCtx,
    sources: &[Loc],
    dest: &Loc,
    mut policy: ConflictPolicy,
    is_move: bool,
    stamp: &str,
    workers: usize,
) -> Result<Option<Value>, String> {
    let dest = End::of(dest)?;
    match dest.stat(rc)? {
        Some(m) if m.is_dir => {}
        Some(_) => return Err(format!("目的地不是資料夾：{}", dest.display())),
        None => return Err(format!("找不到目的地：{}", dest.display())),
    }
    ctx.set_scanning();
    let mut plans = Vec::new();
    for s in sources {
        let src = End::of(s)?;
        if let Some(p) = scan(rc, ctx, &src)? {
            plans.push(p);
        }
    }
    for p in &plans {
        if p.is_dir && p.src.contains(&dest) {
            return Err(format!(
                "不能把資料夾放到它自己裡面：{} → {}",
                p.src.display(),
                dest.display()
            ));
        }
    }
    let (files, bytes) = plans
        .iter()
        .fold((0u64, 0u64), |(f, b), p| (f + p.files.len() as u64, b + p.bytes));
    ctx.set_totals(files, bytes);
    // 目的地現在有什麼（只列一層；合併資料夾時再列那個資料夾）。
    let top = index_of(rc, ctx, &dest, false)?;
    let n = Counts {
        done: AtomicU64::new(0),
        skipped: AtomicU64::new(0),
    };
    let mut works = Vec::new();
    let mut emptied = Vec::new();
    for p in &plans {
        if ctx.checkpoint().is_err() {
            return Err(CANCELLED.into());
        }
        let name = p.src.name();
        let target = dest.join(&name);
        let tm = top.get(&name).copied();
        if is_move && p.src.parent().as_ref() == Some(&dest) {
            ctx.error(&p.src.display(), "已經在這個資料夾裡，不用搬");
            n.skip_plan(ctx, p);
            continue;
        }
        // 同一個帳號裡搬移、目的地沒有同名：直接在雲端改名，不下載。
        if is_move && p.src.same_remote(&dest) && tm.is_none() {
            if let (End::Remote { remote, path }, End::Remote { path: tp, .. }) = (&p.src, &target) {
                ctx.set_current(&p.src.display());
                match remote::move_within(rc, remote, path, tp, p.is_dir) {
                    Ok(()) => {
                        ctx.add_bytes(p.bytes);
                        for _ in &p.files {
                            ctx.file_done();
                        }
                        n.done.fetch_add(p.files.len().max(1) as u64, Ordering::Relaxed);
                    }
                    Err(e) => {
                        ctx.error(&p.src.display(), &e.message);
                        n.skip_plan(ctx, p);
                    }
                }
                continue;
            }
        }
        if !p.is_dir {
            let f = &p.files[0];
            let src_stamp = Stamp {
                size: f.size,
                mtime: f.mtime,
            };
            match decide(rc, ctx, &mut policy, Some(src_stamp), tm, &target, p.src == target, false)? {
                Decision::Skip => n.skip_plan(ctx, p),
                Decision::Write(dst, replace) => works.push(Work {
                    src: p.src.clone(),
                    dst,
                    size: f.size,
                    replace,
                }),
            }
            continue;
        }
        // 資料夾：目的地是同名資料夾就合併；是檔案就問（只能兩個都保留或略過）。
        let (root, merging) = match tm {
            Some(m) if m.is_dir => (target.clone(), true),
            Some(_) => match decide(rc, ctx, &mut policy, None, tm, &target, false, true)? {
                Decision::Skip => {
                    n.skip_plan(ctx, p);
                    continue;
                }
                Decision::Write(e, _) => (e, false),
            },
            None => (target.clone(), false),
        };
        ctx.set_current(&root.display());
        if let Err(m) = mkdir_end(rc, &root) {
            ctx.error(&root.display(), &format!("建不了資料夾：{m}"));
            n.skip_plan(ctx, p);
            continue;
        }
        let existing = if merging {
            index_of(rc, ctx, &root, true)?
        } else {
            HashMap::new()
        };
        // 只建「底下沒有檔案」的資料夾；其他的放檔案時 rclone 會自動建。
        let mut has_files: HashSet<&str> = HashSet::new();
        for f in &p.files {
            let mut r = f.rel.as_str();
            while let Some((up, _)) = r.rsplit_once('/') {
                if !has_files.insert(up) {
                    break;
                }
                r = up;
            }
        }
        for d in &p.dirs {
            if has_files.contains(d.as_str()) || existing.get(d).map(|m| m.is_dir).unwrap_or(false) {
                continue;
            }
            if let Err(m) = mkdir_end(rc, &root.join(d)) {
                ctx.error(&root.join(d).display(), &format!("建不了資料夾：{m}"));
            }
        }
        for f in &p.files {
            if ctx.checkpoint().is_err() {
                return Err(CANCELLED.into());
            }
            let src = p.src.join(&f.rel);
            let t = root.join(&f.rel);
            let src_stamp = Stamp {
                size: f.size,
                mtime: f.mtime,
            };
            match decide(rc, ctx, &mut policy, Some(src_stamp), existing.get(&f.rel).copied(), &t, src == t, false)? {
                Decision::Skip => {
                    ctx.add_bytes(f.size);
                    ctx.file_done();
                    n.skipped.fetch_add(1, Ordering::Relaxed);
                }
                Decision::Write(dst, replace) => works.push(Work {
                    src,
                    dst,
                    size: f.size,
                    replace,
                }),
            }
        }
        if is_move {
            emptied.push(p);
        }
    }
    ctx.set_running();
    if !run_works(rc, ctx, works, is_move, stamp, workers, &n) {
        return Err(CANCELLED.into());
    }
    for p in emptied {
        remove_empty_dirs(rc, p);
    }
    Ok(Some(json!({
        "done": n.done.load(Ordering::Relaxed),
        "skipped": n.skipped.load(Ordering::Relaxed),
    })))
}

/// 雲端項目放進回收區。
pub fn recycle_all(rc: &Rclone, ctx: &JobCtx, sources: &[Loc], stamp: &str) -> Result<Option<Value>, String> {
    ctx.set_totals(sources.len() as u64, 0);
    ctx.set_running();
    let mut done = 0u64;
    for s in sources {
        if ctx.checkpoint().is_err() {
            return Err(CANCELLED.into());
        }
        let Loc::Remote { remote, path } = s else {
            return Err("內部錯誤：不是雲端位置".into());
        };
        ctx.set_current(&s.display());
        match remote::recycle(rc, remote, path, stamp) {
            Ok(_) => done += 1,
            Err(e) => ctx.error(&s.display(), &e.message),
        }
        ctx.file_done();
    }
    Ok(Some(json!({"done": done})))
}

/// 雲端回收區的項目放回原位。原位有東西就問（取代＝現在那份放進回收區）。
pub fn restore_all(
    rc: &Rclone,
    ctx: &JobCtx,
    sources: &[Loc],
    mut policy: ConflictPolicy,
    stamp: &str,
) -> Result<Option<Value>, String> {
    ctx.set_totals(sources.len() as u64, 0);
    ctx.set_running();
    let mut done = 0u64;
    for s in sources {
        if ctx.checkpoint().is_err() {
            return Err(CANCELLED.into());
        }
        let Loc::Remote { remote, path } = s else {
            return Err("內部錯誤：不是雲端位置".into());
        };
        ctx.set_current(&s.display());
        let Some(orig) = remote::restore_target(path) else {
            ctx.error(&s.display(), "這不是回收區裡的項目（選時間資料夾裡面的檔案或資料夾）");
            ctx.file_done();
            continue;
        };
        let src = End::Remote {
            remote: remote.clone(),
            path: path.clone(),
        };
        let target = End::Remote {
            remote: remote.clone(),
            path: orig,
        };
        let Some(sm) = src.stat(rc)? else {
            ctx.error(&s.display(), "找不到（可能已經被移走）");
            ctx.file_done();
            continue;
        };
        let tm = target.stat(rc)?;
        let dst = match decide(rc, ctx, &mut policy, Some(sm.stamp()), tm, &target, false, sm.is_dir)? {
            Decision::Skip => {
                ctx.file_done();
                continue;
            }
            Decision::Write(d, Some(expect)) => {
                match d.stat(rc)? {
                    Some(m) if m.stamp() == expect => {
                        if let Err(m) = recycle_end(rc, &d, stamp) {
                            ctx.error(&d.display(), &format!("現在的那份放不進回收區，沒有還原：{m}"));
                            ctx.file_done();
                            continue;
                        }
                    }
                    Some(_) => {
                        ctx.error(&d.display(), "原位的檔案剛被改過，沒有取代");
                        ctx.file_done();
                        continue;
                    }
                    None => {}
                }
                d
            }
            Decision::Write(d, None) => d,
        };
        if let End::Remote { path: to, .. } = &dst {
            match remote::move_within(rc, remote, path, to, sm.is_dir) {
                Ok(()) => done += 1,
                Err(e) => ctx.error(&s.display(), &format!("還原失敗：{}", e.message)),
            }
        }
        ctx.file_done();
    }
    Ok(Some(json!({"done": done})))
}

/// 雲端檔案下載到暫存資料夾（「開啟」用）。回傳下載好的檔案。
pub fn fetch_to_temp(rc: &Rclone, ctx: &JobCtx, remote_name: &str, path: &str, cache: &Path) -> Result<PathBuf, String> {
    let src = End::Remote {
        remote: remote_name.to_string(),
        path: path.to_string(),
    };
    let meta = src.stat(rc)?.ok_or("找不到（可能已經被移走）")?;
    if meta.is_dir {
        return Err("資料夾不能直接開啟".into());
    }
    let size = meta.size.unwrap_or(0);
    ctx.set_totals(1, size);
    ctx.set_running();
    let dir = cache.join(fsops::unique_suffix());
    fs::create_dir_all(&dir).map_err(|e| crate::error::io_text(&e))?;
    let dst = dir.join(remote::name_of(path));
    let mut counted = 0;
    rc_file(rc, ctx, &src, &End::Local(dst.clone()), false, size, &mut counted)?;
    ctx.file_done();
    Ok(dst)
}
