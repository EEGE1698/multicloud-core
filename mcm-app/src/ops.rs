//! 傳輸工作：複製、搬移、放進回收區、從回收區還原。全部在背景執行緒裡跑（[`crate::jobs`]）。
//!
//! - 複製：逐檔「暫存 → 驗證 → 不覆蓋地放上去」；資料夾遇到同名資料夾就合併。
//! - 搬移：同一顆碟直接改名（瞬間、不搬內容）；跨碟＝複製 → 驗證 → 才拿掉來源。
//! - 同名衝突：問你（取代＝舊的進回收區／兩個都保留／略過），可以「其餘都這樣做」。
//! - 「取代」永遠不會拿來源去取代它自己（同一個檔案）。

use crate::fsops::{
    self, copy_file, free_name, inside_recycle, recycle, rename_no_replace, restore_target,
    stamp_of, CopyErr, CopyHooks, Kind, RenameErr, Replace, Stamp, PARTIAL_PREFIX,
};
use crate::jobs::{Choice, JobCtx, Question};
use crate::loc::{display, Loc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Ask,
    Replace,
    Skip,
    KeepBoth,
}

/// 一個要處理的來源（頂層選取的項目）。
struct Top {
    src: PathBuf,
    name: String,
    is_dir: bool,
    /// 資料夾底下的所有項目（相對路徑；資料夾一定排在它的內容前面）。
    items: Vec<Item>,
    files: u64,
    bytes: u64,
}

struct Item {
    rel: PathBuf,
    is_dir: bool,
    size: u64,
}

fn local_paths(sources: &[Loc]) -> Result<Vec<PathBuf>, String> {
    sources
        .iter()
        .map(|l| match l {
            Loc::Local { path } if !path.is_empty() => Ok(crate::loc::fs_path(path)),
            Loc::Local { .. } => Err("「此電腦」不能當成來源".to_string()),
            Loc::Remote { .. } => Err("雲端帳號還沒接上（下一版）".to_string()),
        })
        .collect()
}

/// 掃描來源：算出總檔案數與大小，資料夾展開成清單。符號連結與自己的暫存檔不處理。
fn scan(ctx: &JobCtx, srcs: &[PathBuf]) -> Result<Vec<Top>, String> {
    let mut tops = Vec::new();
    for src in srcs {
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| format!("{} 是根目錄，不能當成來源", display(src)))?;
        let md = match fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(e) => {
                ctx.error(
                    &display(src),
                    &format!("讀不到：{}", crate::error::io_text(&e)),
                );
                continue;
            }
        };
        if md.file_type().is_symlink() {
            ctx.error(&display(src), "符號連結／捷徑目標沒有處理");
            continue;
        }
        let mut top = Top {
            src: src.clone(),
            name,
            is_dir: md.is_dir(),
            items: Vec::new(),
            files: 0,
            bytes: 0,
        };
        if md.is_dir() {
            let mut stack = vec![PathBuf::new()];
            while let Some(rel) = stack.pop() {
                let dir = src.join(&rel);
                let rd = match fs::read_dir(&dir) {
                    Ok(r) => r,
                    Err(e) => {
                        ctx.error(
                            &display(&dir),
                            &format!("讀不到這個資料夾：{}", crate::error::io_text(&e)),
                        );
                        continue;
                    }
                };
                let mut children: Vec<(PathBuf, bool, u64)> = Vec::new();
                for ent in rd.flatten() {
                    let n = ent.file_name();
                    let n_str = n.to_string_lossy();
                    if n_str.starts_with(PARTIAL_PREFIX) {
                        continue;
                    }
                    let crel = rel.join(&n);
                    let Ok(ft) = ent.file_type() else { continue };
                    if ft.is_symlink() {
                        ctx.error(&display(&src.join(&crel)), "符號連結／捷徑目標沒有處理");
                    } else if ft.is_dir() {
                        children.push((crel, true, 0));
                    } else if ft.is_file() {
                        let size = ent.metadata().map(|m| m.len()).unwrap_or(0);
                        children.push((crel, false, size));
                    } else {
                        ctx.error(&display(&src.join(&crel)), "不是一般檔案，沒有處理");
                    }
                }
                children.sort_by(|a, b| a.0.cmp(&b.0));
                for (crel, is_dir, size) in children {
                    if is_dir {
                        top.items.push(Item {
                            rel: crel.clone(),
                            is_dir: true,
                            size: 0,
                        });
                        stack.push(crel);
                    } else {
                        top.files += 1;
                        top.bytes += size;
                        top.items.push(Item {
                            rel: crel,
                            is_dir: false,
                            size,
                        });
                    }
                }
            }
            // 堆疊是後進先出：重新排序，確保資料夾在它的內容之前。
            top.items.sort_by(|a, b| a.rel.cmp(&b.rel));
        } else if md.is_file() {
            top.files = 1;
            top.bytes = md.len();
        } else {
            ctx.error(&display(src), "不是一般檔案，沒有處理");
            continue;
        }
        tops.push(top);
    }
    Ok(tops)
}

enum Decision {
    /// 寫到這裡（`Some` = 取代時看到的目的地版本）。
    Write(PathBuf, Option<Stamp>),
    Skip,
}

/// 目的地 `target` 被占用時怎麼辦。`same`＝目的地就是來源本身（不能取代）。
fn decide(
    ctx: &JobCtx,
    policy: &mut ConflictPolicy,
    src_md: Option<&fs::Metadata>,
    target: &Path,
    same: bool,
    src_is_dir: bool,
) -> Result<Decision, String> {
    let Ok(tmd) = fs::symlink_metadata(target) else {
        return Ok(Decision::Write(target.to_path_buf(), None));
    };
    let can_replace = !same && !src_is_dir && tmd.is_file();
    let choice = match *policy {
        ConflictPolicy::Ask => {
            let a = ctx
                .ask(Question {
                    kind: "exists".into(),
                    path: display(target),
                    name: target
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    src: src_md.map(stamp_of),
                    dst: Some(stamp_of(&tmd)),
                    dst_is_dir: tmd.is_dir(),
                    can_replace,
                })
                .map_err(|_| "已取消".to_string())?;
            let c = a.choice;
            if a.apply_all {
                *policy = match c {
                    Choice::Replace => ConflictPolicy::Replace,
                    Choice::Skip => ConflictPolicy::Skip,
                    Choice::KeepBoth | Choice::Cancel => ConflictPolicy::KeepBoth,
                };
            }
            c
        }
        ConflictPolicy::Replace => Choice::Replace,
        ConflictPolicy::Skip => Choice::Skip,
        ConflictPolicy::KeepBoth => Choice::KeepBoth,
    };
    Ok(match choice {
        Choice::Replace if can_replace => {
            Decision::Write(target.to_path_buf(), Some(stamp_of(&tmd)))
        }
        Choice::Skip => Decision::Skip,
        Choice::Cancel => return Err("已取消".into()),
        // 不能取代（資料夾、或就是它自己）時，「取代」當成「兩個都保留」。
        _ => {
            let parent = target.parent().unwrap_or(Path::new(""));
            let name = target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Decision::Write(free_name(parent, &name), None)
        }
    })
}

/// 複製一個檔案（含進度、暫停、取消、驗證）。
fn copy_one(
    ctx: &JobCtx,
    src: &Path,
    dst: &Path,
    verify: bool,
    replace: Option<Stamp>,
    stamp: &str,
) -> Result<(), CopyErr> {
    ctx.set_current(&display(src));
    let mut progress = |n: u64| ctx.add_bytes(n);
    let mut checkpoint = || ctx.checkpoint().is_ok();
    let mut status = |s: &str| {
        if s == "verify" {
            ctx.set_message("驗證中");
        }
    };
    let mut hooks = CopyHooks {
        progress: &mut progress,
        checkpoint: &mut checkpoint,
        status: &mut status,
    };
    let r = copy_file(
        src,
        dst,
        verify,
        replace.map(|expect| Replace { expect, stamp }),
        &mut hooks,
    );
    ctx.set_message("");
    r.map(|_| ())
}

fn ensure_dest_dir(dest: &Loc) -> Result<PathBuf, String> {
    let p = dest
        .local_path()
        .ok_or_else(|| "目的地要是本機資料夾（雲端下一版）".to_string())?;
    match fs::metadata(&p) {
        Ok(m) if m.is_dir() => Ok(p),
        Ok(_) => Err(format!("目的地不是資料夾：{}", display(&p))),
        Err(e) => Err(format!(
            "打不開目的地：{}（{}）",
            display(&p),
            crate::error::io_text(&e)
        )),
    }
}

fn check_not_into_itself(tops: &[Top], dest: &Path) -> Result<(), String> {
    for t in tops {
        if t.is_dir && dest.starts_with(&t.src) {
            return Err(format!(
                "不能把資料夾放到它自己裡面：{} → {}",
                display(&t.src),
                display(dest)
            ));
        }
    }
    Ok(())
}

pub struct Summary {
    pub done: u64,
    pub skipped: u64,
}

impl Summary {
    fn json(&self) -> Value {
        json!({"done": self.done, "skipped": self.skipped})
    }
}

/// 複製或搬移。`stamp`＝這個工作放進回收區時用的時間資料夾名稱。
pub fn transfer(
    ctx: &JobCtx,
    sources: &[Loc],
    dest: &Loc,
    mut policy: ConflictPolicy,
    is_move: bool,
    verify: bool,
    stamp: &str,
) -> Result<Option<Value>, String> {
    let dest_dir = ensure_dest_dir(dest)?;
    let srcs = local_paths(sources)?;
    ctx.set_scanning();
    let tops = scan(ctx, &srcs)?;
    check_not_into_itself(&tops, &dest_dir)?;
    let (files, bytes) = tops
        .iter()
        .fold((0, 0), |(f, b), t| (f + t.files, b + t.bytes));
    ctx.set_totals(files, bytes);
    ctx.set_running();
    // 搬移一律驗證：驗證過才拿掉來源。
    let verify = verify || is_move;
    let mut sum = Summary {
        done: 0,
        skipped: 0,
    };
    for top in &tops {
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        let target = dest_dir.join(&top.name);
        if is_move && top.src.parent() == Some(dest_dir.as_path()) {
            ctx.error(&display(&top.src), "已經在這個資料夾裡，不用搬");
            skip_top(ctx, top, &mut sum);
            continue;
        }
        if is_move && fs::symlink_metadata(&target).is_err() {
            // 同一顆碟：整個直接改名。
            match rename_no_replace(&top.src, &target) {
                Ok(()) => {
                    ctx.add_bytes(top.bytes);
                    for _ in 0..top.files {
                        ctx.file_done();
                    }
                    sum.done += top.files.max(1);
                    continue;
                }
                Err(RenameErr::CrossDevice) | Err(RenameErr::Exists) => {}
                Err(e) => {
                    ctx.error(&display(&top.src), &format!("搬不動：{}", e.text()));
                    skip_top(ctx, top, &mut sum);
                    continue;
                }
            }
        }
        if top.is_dir {
            transfer_dir(
                ctx,
                top,
                &target,
                &mut policy,
                is_move,
                verify,
                stamp,
                &mut sum,
            )?;
        } else {
            let same = top.src == target;
            let md = fs::metadata(&top.src).ok();
            match decide(ctx, &mut policy, md.as_ref(), &target, same, false)? {
                Decision::Skip => {
                    ctx.add_bytes(top.bytes);
                    ctx.file_done();
                    sum.skipped += 1;
                }
                Decision::Write(dst, replace) => {
                    move_or_copy_file(
                        ctx, &top.src, &dst, top.bytes, replace, is_move, verify, stamp, &mut sum,
                    )?;
                }
            }
        }
    }
    Ok(Some(sum.json()))
}

fn skip_top(ctx: &JobCtx, top: &Top, sum: &mut Summary) {
    ctx.add_bytes(top.bytes);
    for _ in 0..top.files {
        ctx.file_done();
    }
    sum.skipped += top.files.max(1);
}

#[allow(clippy::too_many_arguments)]
fn move_or_copy_file(
    ctx: &JobCtx,
    src: &Path,
    dst: &Path,
    size: u64,
    replace: Option<Stamp>,
    is_move: bool,
    verify: bool,
    stamp: &str,
    sum: &mut Summary,
) -> Result<(), String> {
    if is_move {
        // 同一顆碟：取代時先把目的地舊版放進回收區（核對過版本），再改名。
        let same_dev_try = match replace {
            None => rename_no_replace(src, dst),
            Some(expect) => match fs::symlink_metadata(dst) {
                Ok(m) if m.is_file() && stamp_of(&m) == expect => {
                    // 先試一次「不同碟」：不同碟就不先回收，交給複製流程處理。
                    if !same_volume(src, dst) {
                        Err(RenameErr::CrossDevice)
                    } else {
                        match recycle(dst, stamp) {
                            Ok(_) => rename_no_replace(src, dst),
                            Err(m) => {
                                ctx.error(
                                    &display(dst),
                                    &format!("舊版放不進回收區，沒有取代：{m}"),
                                );
                                ctx.add_bytes(size);
                                ctx.file_done();
                                sum.skipped += 1;
                                return Ok(());
                            }
                        }
                    }
                }
                Ok(_) => {
                    ctx.error(&display(dst), "目的地在你決定取代之後又被改過，沒有取代");
                    ctx.add_bytes(size);
                    ctx.file_done();
                    sum.skipped += 1;
                    return Ok(());
                }
                Err(_) => rename_no_replace(src, dst),
            },
        };
        match same_dev_try {
            Ok(()) => {
                ctx.add_bytes(size);
                ctx.file_done();
                sum.done += 1;
                return Ok(());
            }
            Err(RenameErr::CrossDevice) => {}
            Err(e) => {
                ctx.error(&display(src), &format!("搬不動：{}", e.text()));
                ctx.add_bytes(size);
                ctx.file_done();
                sum.skipped += 1;
                return Ok(());
            }
        }
    }
    let before = current_bytes(ctx);
    match copy_one(ctx, src, dst, verify, replace, stamp) {
        Ok(()) => {
            if is_move {
                // 目的地已經驗證過，才拿掉來源。
                if let Err(e) = fs::remove_file(src) {
                    ctx.error(
                        &display(src),
                        &format!(
                            "已經複製並驗證到 {}，但來源拿不掉（{}），兩邊都還在",
                            display(dst),
                            crate::error::io_text(&e)
                        ),
                    );
                }
            }
            ctx.file_done();
            sum.done += 1;
            Ok(())
        }
        Err(CopyErr::Cancelled) => Err("已取消".into()),
        Err(CopyErr::Failed(m)) => {
            ctx.error(&display(src), &m);
            // 進度補齊：這個檔案算處理過了（沒成功）。
            let wrote = current_bytes(ctx).saturating_sub(before);
            ctx.add_bytes(size.saturating_sub(wrote));
            ctx.file_done();
            sum.skipped += 1;
            Ok(())
        }
    }
}

fn current_bytes(ctx: &JobCtx) -> u64 {
    ctx.bytes_done()
}

fn same_volume(a: &Path, b: &Path) -> bool {
    match (
        fsops::volume_root(a),
        b.parent().and_then(fsops::volume_root),
    ) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_dir(
    ctx: &JobCtx,
    top: &Top,
    target: &Path,
    policy: &mut ConflictPolicy,
    is_move: bool,
    verify: bool,
    stamp: &str,
    sum: &mut Summary,
) -> Result<(), String> {
    // 頂層資料夾：目的地是同名資料夾就合併；是檔案就問（不能取代，只能兩個都保留或略過）。
    let root_target = match fs::symlink_metadata(target) {
        Ok(m) if m.is_dir() => target.to_path_buf(),
        Ok(_) => match decide(ctx, policy, None, target, false, true)? {
            Decision::Skip => {
                skip_top(ctx, top, sum);
                return Ok(());
            }
            Decision::Write(p, _) => p,
        },
        Err(_) => target.to_path_buf(),
    };
    if let Err(e) = fs::create_dir_all(&root_target) {
        ctx.error(
            &display(&root_target),
            &format!("建不了資料夾：{}", crate::error::io_text(&e)),
        );
        skip_top(ctx, top, sum);
        return Ok(());
    }
    // 來源相對路徑 → 目的地資料夾（None＝這一支略過了）。
    let mut dirs: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    dirs.insert(PathBuf::new(), Some(root_target.clone()));
    for item in &top.items {
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        let parent_rel = item.rel.parent().map(Path::to_path_buf).unwrap_or_default();
        let Some(Some(parent_dst)) = dirs.get(&parent_rel).cloned() else {
            // 上層略過了：整支略過。
            if item.is_dir {
                dirs.insert(item.rel.clone(), None);
            } else {
                ctx.add_bytes(item.size);
                ctx.file_done();
                sum.skipped += 1;
            }
            continue;
        };
        let name = item
            .rel
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        let t = parent_dst.join(&name);
        let src = top.src.join(&item.rel);
        if item.is_dir {
            let dst = match fs::symlink_metadata(&t) {
                Ok(m) if m.is_dir() => Some(t),
                Ok(_) => match decide(ctx, policy, None, &t, false, true)? {
                    Decision::Skip => None,
                    Decision::Write(p, _) => Some(p),
                },
                Err(_) => Some(t),
            };
            if let Some(d) = &dst {
                if let Err(e) = fs::create_dir_all(d) {
                    ctx.error(
                        &display(d),
                        &format!("建不了資料夾：{}", crate::error::io_text(&e)),
                    );
                    dirs.insert(item.rel.clone(), None);
                    continue;
                }
            }
            dirs.insert(item.rel.clone(), dst);
        } else {
            let md = fs::metadata(&src).ok();
            match decide(ctx, policy, md.as_ref(), &t, src == t, false)? {
                Decision::Skip => {
                    ctx.add_bytes(item.size);
                    ctx.file_done();
                    sum.skipped += 1;
                }
                Decision::Write(dst, replace) => {
                    move_or_copy_file(
                        ctx, &src, &dst, item.size, replace, is_move, verify, stamp, sum,
                    )?;
                }
            }
        }
    }
    if is_move {
        remove_empty_dirs(top);
    }
    Ok(())
}

/// 搬移後拿掉來源裡已經空掉的資料夾（只拿空的；有東西留下的就留著）。
fn remove_empty_dirs(top: &Top) {
    let mut dirs: Vec<&Item> = top.items.iter().filter(|i| i.is_dir).collect();
    dirs.sort_by_key(|i| std::cmp::Reverse(i.rel.components().count()));
    for d in dirs {
        let _ = fs::remove_dir(top.src.join(&d.rel));
    }
    let _ = fs::remove_dir(&top.src);
}

/// 放進回收區。
pub fn recycle_all(ctx: &JobCtx, sources: &[Loc], stamp: &str) -> Result<Option<Value>, String> {
    let srcs = local_paths(sources)?;
    ctx.set_totals(srcs.len() as u64, 0);
    let mut done = 0u64;
    let mut places: Vec<String> = Vec::new();
    for src in &srcs {
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        ctx.set_current(&display(src));
        if src.parent().is_none() || src.file_name().is_none() {
            ctx.error(&display(src), "磁碟機根目錄不能放進回收區");
        } else {
            match recycle(src, stamp) {
                Ok(dest) => {
                    done += 1;
                    if let Some(base) = recycle_base(&dest) {
                        if !places.contains(&base) {
                            places.push(base);
                        }
                    }
                }
                Err(m) => ctx.error(&display(src), &m),
            }
        }
        ctx.file_done();
    }
    Ok(Some(json!({"done": done, "recycle_dirs": places})))
}

/// 回收區裡某個項目所在的 `<根>\.mc-recycle\<時間>` 資料夾。
fn recycle_base(p: &Path) -> Option<String> {
    let comps: Vec<_> = p.components().collect();
    let i = comps
        .iter()
        .position(|c| c.as_os_str() == fsops::RECYCLE_DIR)?;
    let mut b = PathBuf::new();
    for c in comps.iter().take(i + 2) {
        b.push(c.as_os_str());
    }
    Some(display(&b))
}

/// 從回收區放回原位。原位已經有東西就問（取代＝現在那份放進回收區）。
pub fn restore_all(
    ctx: &JobCtx,
    sources: &[Loc],
    mut policy: ConflictPolicy,
    stamp: &str,
) -> Result<Option<Value>, String> {
    let srcs = local_paths(sources)?;
    ctx.set_totals(srcs.len() as u64, 0);
    let mut done = 0u64;
    for src in &srcs {
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        ctx.set_current(&display(src));
        let Some(orig) = (inside_recycle(src)).then(|| restore_target(src)).flatten() else {
            ctx.error(
                &display(src),
                "這不是回收區裡的項目（選回收區時間資料夾裡面的檔案或資料夾）",
            );
            ctx.file_done();
            continue;
        };
        if let Some(parent) = orig.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                ctx.error(
                    &display(&orig),
                    &format!("建不了原本的資料夾：{}", crate::error::io_text(&e)),
                );
                ctx.file_done();
                continue;
            }
        }
        let src_md = fs::symlink_metadata(src).ok();
        let is_dir = src_md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let dst = match decide(ctx, &mut policy, src_md.as_ref(), &orig, false, is_dir)? {
            Decision::Skip => {
                ctx.file_done();
                continue;
            }
            Decision::Write(p, Some(expect)) => {
                // 取代：原位現在那份先進回收區（核對過版本）。
                match fs::symlink_metadata(&p) {
                    Ok(m) if stamp_of(&m) == expect => {
                        if let Err(m) = recycle(&p, stamp) {
                            ctx.error(
                                &display(&p),
                                &format!("現在的那份放不進回收區，沒有還原：{m}"),
                            );
                            ctx.file_done();
                            continue;
                        }
                    }
                    Ok(_) => {
                        ctx.error(&display(&p), "原位的檔案剛被改過，沒有取代");
                        ctx.file_done();
                        continue;
                    }
                    Err(_) => {}
                }
                p
            }
            Decision::Write(p, None) => p,
        };
        match rename_no_replace(src, &dst) {
            Ok(()) => done += 1,
            Err(e) => ctx.error(&display(src), &format!("還原失敗：{}", e.text())),
        }
        ctx.file_done();
    }
    Ok(Some(json!({"done": done})))
}

/// 測試與介面共用：目前資料夾裡某個名字的種類。
pub fn kind_of(p: &Path) -> Option<Kind> {
    let m = fs::symlink_metadata(p).ok()?;
    Some(if m.file_type().is_symlink() {
        Kind::Link
    } else if m.is_dir() {
        Kind::Dir
    } else if m.is_file() {
        Kind::File
    } else {
        Kind::Other
    })
}
