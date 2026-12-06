//! 雲端帳號裡的檔案操作（透過 rclone）：列目錄、查詢、建資料夾、改名、放進雲端回收區、還原、空間。
//!
//! 雲端的「刪除」一樣是搬進回收區：`帳號:.mc-recycle/<時間>/原本的路徑`（不用各家雲端自己的垃圾桶——
//! 那些會被服務自動清掉，例如 Google Drive 30 天）。

use crate::error::ApiError;
use crate::fsops::{Entry, Kind, Listing, RECYCLE_DIR};
use crate::loc::Loc;
use crate::rclone::{no_overwrite, Rclone};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    /// 相對於帳號根目錄（遞迴列表時含子資料夾）。
    pub path: String,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub is_dir: bool,
    /// 雲端給的雜湊（rclone 的名稱 → 十六進位），只有要求時才有。
    pub hashes: std::collections::BTreeMap<String, String>,
}

pub fn fs_of(remote: &str) -> String {
    format!("{remote}:")
}

/// `帳號:路徑` 形式（rclone 把它當成一個「資料夾當根」的 fs）。
pub fn fs_at(remote: &str, path: &str) -> String {
    format!("{remote}:{path}")
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

pub fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
}

pub fn name_of(path: &str) -> &str {
    path.rsplit_once('/').map(|(_, n)| n).unwrap_or(path)
}

/// RFC 3339（`2026-11-07T07:00:31.579Z`、`…+08:00`）→ Unix 秒。
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't' && b[10] != b' ') {
        return None;
    }
    let num = |a: usize, z: usize| -> Option<i64> { s.get(a..z)?.parse::<i64>().ok() };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).map(|c| c.is_ascii_digit()).unwrap_or(false) {
            i += 1;
        }
    }
    let offset = match b.get(i) {
        Some(b'Z') | Some(b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh = num(i + 1, i + 3)?;
            let om = num(i + 4, i + 6)?;
            let o = oh * 3600 + om * 60;
            if *sign == b'+' {
                o
            } else {
                -o
            }
        }
        _ => return None,
    };
    // 公曆日期 → 從 1970-01-01 起的天數（Howard Hinnant 的演算法）。
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset)
}

fn item_of(v: &Value) -> Option<Item> {
    let size = v["Size"].as_i64().unwrap_or(-1);
    let hashes = v["Hashes"]
        .as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, h)| h.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_lowercase())))
                .collect()
        })
        .unwrap_or_default();
    Some(Item {
        name: v["Name"].as_str()?.to_string(),
        path: v["Path"].as_str()?.to_string(),
        size: (size >= 0).then_some(size as u64),
        mtime: v["ModTime"].as_str().and_then(parse_rfc3339),
        is_dir: v["IsDir"].as_bool().unwrap_or(false),
        hashes,
    })
}

pub fn list_items(rc: &Rclone, remote: &str, path: &str, recurse: bool) -> Result<Vec<Item>, ApiError> {
    list_items_opt(rc, remote, path, recurse, false)
}

/// 列目錄；`hashes`＝連雜湊一起要（雲端多半是現成的資料，不用下載）。
pub fn list_items_opt(rc: &Rclone, remote: &str, path: &str, recurse: bool, hashes: bool) -> Result<Vec<Item>, ApiError> {
    list_items_kinds(rc, remote, path, recurse, if hashes { None } else { Some(&[]) })
}

/// 列目錄，只要指定的雜湊種類（`None`＝全部；`Some(&[])`＝不要）。本機資料夾的雜湊要讀內容，只要用得到的。
pub fn list_items_kinds(rc: &Rclone, remote: &str, path: &str, recurse: bool, kinds: Option<&[&str]>) -> Result<Vec<Item>, ApiError> {
    let mut opt = json!({"recurse": recurse, "showHash": kinds.map(|k| !k.is_empty()).unwrap_or(true)});
    if let Some(k) = kinds.filter(|k| !k.is_empty()) {
        opt["hashTypes"] = json!(k);
    }
    let v = rc.rc("operations/list", json!({"fs": fs_of(remote), "remote": path, "opt": opt}))?;
    Ok(v["list"]
        .as_array()
        .map(|a| a.iter().filter_map(item_of).collect())
        .unwrap_or_default())
}

/// 一個帳號的能力：修改時間能不能保留、有哪些雜湊、是不是其實是本機資料夾。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caps {
    pub mtime_ok: bool,
    pub hashes: Vec<String>,
    pub is_local: bool,
}

/// rclone 的「不支援修改時間」＝精度 100 年（奈秒）。
const MODTIME_NOT_SUPPORTED: i64 = 3_153_600_000_000_000_000;

pub fn caps(rc: &Rclone, remote: &str) -> Result<Caps, ApiError> {
    let v = rc.rc("operations/fsinfo", json!({"fs": fs_of(remote)}))?;
    let precision = v["Precision"].as_i64().unwrap_or(MODTIME_NOT_SUPPORTED);
    Ok(Caps {
        mtime_ok: precision < 10_000_000_000, // 10 秒以內的精度才算數
        hashes: v["Hashes"]
            .as_array()
            .map(|a| a.iter().filter_map(|h| h.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        is_local: v["Features"]["IsLocal"].as_bool().unwrap_or(false),
    })
}

/// 請 rclone 算本機檔案的某種雜湊（例如 OneDrive 的 quickxor），比對雲端那份用。
pub fn local_hash(rc: &Rclone, file: &std::path::Path, kind: &str) -> Option<String> {
    let dir = file.parent()?;
    let name = file.file_name()?.to_string_lossy().into_owned();
    let v = rc
        .rc(
            "operations/stat",
            json!({"fs": crate::loc::display(dir), "remote": name, "opt": {"showHash": true, "hashTypes": [kind]}}),
        )
        .ok()?;
    v["item"]["Hashes"][kind].as_str().map(str::to_lowercase)
}

/// 查一個路徑：不存在回傳 `None`（讀不到則是錯誤，不是「不存在」）。
pub fn stat(rc: &Rclone, remote: &str, path: &str) -> Result<Option<Item>, ApiError> {
    if path.is_empty() {
        return Ok(Some(Item {
            name: remote.to_string(),
            path: String::new(),
            size: None,
            mtime: None,
            is_dir: true,
            hashes: Default::default(),
        }));
    }
    let v = rc.rc("operations/stat", json!({"fs": fs_of(remote), "remote": path}))?;
    Ok(if v["item"].is_null() { None } else { item_of(&v["item"]) })
}

type AboutCache = HashMap<String, (Instant, Option<u64>)>;
static ABOUT: Mutex<Option<AboutCache>> = Mutex::new(None);

/// 雲端剩餘空間（有些服務不提供）。快取一分鐘。
pub fn free_space(rc: &Rclone, remote: &str) -> Option<u64> {
    {
        let g = ABOUT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, v)) = g.as_ref().and_then(|m| m.get(remote)) {
            if t.elapsed() < Duration::from_secs(60) {
                return *v;
            }
        }
    }
    let v = rc
        .rc("operations/about", json!({"fs": fs_of(remote)}))
        .ok()
        .and_then(|v| v["free"].as_u64());
    ABOUT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(remote.to_string(), (Instant::now(), v));
    v
}

pub fn inside_recycle(path: &str) -> bool {
    path.split('/').any(|c| c == RECYCLE_DIR)
}

pub fn list(rc: &Rclone, remote: &str, path: &str, show_hidden: bool) -> Result<Listing, ApiError> {
    let items = list_items(rc, remote, path, false)?;
    let mut entries = Vec::new();
    for it in items {
        let hidden = it.name.starts_with('.');
        if hidden && !show_hidden && it.name != RECYCLE_DIR {
            continue;
        }
        entries.push(Entry {
            name: it.name,
            kind: if it.is_dir { Kind::Dir } else { Kind::File },
            size: if it.is_dir { None } else { it.size },
            mtime: it.mtime,
            hidden,
            readonly: false,
            bad_name: false,
            target: None,
            total: None,
            free: None,
        });
    }
    let loc = Loc::Remote {
        remote: remote.to_string(),
        path: path.to_string(),
    };
    Ok(Listing {
        parent: loc.parent(),
        loc,
        entries,
        warnings: Vec::new(),
        in_recycle: inside_recycle(path),
        free: free_space(rc, remote),
        volume: Some(format!("{remote}:")),
    })
}

/// 雲端名稱檢查：跟本機同一套（之後可能要下載到 Windows），再加上不能含 `/`。
fn check_name(name: &str) -> Result<(), ApiError> {
    crate::fsops::check_name(name)
}

pub fn mkdir(rc: &Rclone, remote: &str, parent: &str, name: &str) -> Result<String, ApiError> {
    check_name(name)?;
    let p = join(parent, name);
    if stat(rc, remote, &p)?.is_some() {
        return Err(ApiError::new("exists", "已經有同名的檔案或資料夾"));
    }
    rc.rc("operations/mkdir", json!({"fs": fs_of(remote), "remote": p}))?;
    Ok(p)
}

static GROUP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 每一次 rclone 傳輸用自己的統計組，事後才看得出它到底有沒有寫。
pub fn new_group(tag: &str) -> String {
    let n = GROUP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("mcm-{tag}-{}-{n}", std::process::id())
}

/// 不覆蓋地搬一個檔案（任意兩個位置之間；同一個帳號裡會在雲端直接搬）。
/// rclone 發現目的地已經有同名時會跳過——這裡把那種情況回報成錯誤，不當成搬好了。
pub fn move_file(rc: &Rclone, src_fs: &str, src: &str, dst_fs: &str, dst: &str) -> Result<(), ApiError> {
    copy_or_move(rc, "operations/movefile", src_fs, src, dst_fs, dst)
}

/// 不覆蓋地複製一個檔案（同上，只是不拿掉來源）。
pub fn copy_file(rc: &Rclone, src_fs: &str, src: &str, dst_fs: &str, dst: &str) -> Result<(), ApiError> {
    copy_or_move(rc, "operations/copyfile", src_fs, src, dst_fs, dst)
}

fn copy_or_move(rc: &Rclone, cmd: &str, src_fs: &str, src: &str, dst_fs: &str, dst: &str) -> Result<(), ApiError> {
    let group = new_group("mv");
    let r = rc.rc_long(
        cmd,
        json!({"srcFs": src_fs, "srcRemote": src, "dstFs": dst_fs, "dstRemote": dst,
               "_config": no_overwrite(), "_group": group}),
        &|| false,
    );
    let (_, done) = rc.group_counts(&group);
    rc.drop_group(&group);
    r?;
    if done == 0 {
        return Err(ApiError::new("exists", "目的地已經有同名的檔案，沒有覆蓋"));
    }
    Ok(())
}

/// 不會覆蓋地搬移（同一個帳號裡）。目的地已經有東西就失敗。
pub fn move_within(rc: &Rclone, remote: &str, from: &str, to: &str, is_dir: bool) -> Result<(), ApiError> {
    if stat(rc, remote, to)?.is_some() {
        return Err(ApiError::new("exists", "已經有同名的檔案或資料夾，沒有覆蓋"));
    }
    if !is_dir {
        return move_file(rc, &fs_of(remote), from, &fs_of(remote), to);
    }
    // 雲端支援的話整個資料夾直接改名；不支援就一個一個搬（都不會覆蓋）。
    rc.rc_long(
        "sync/move",
        json!({"srcFs": fs_at(remote, from), "dstFs": fs_at(remote, to),
               "deleteEmptySrcDirs": true, "createEmptySrcDirs": true, "_config": no_overwrite()}),
        &|| false,
    )?;
    // 來源裡還剩檔案＝有些沒搬（目的地途中出現同名）。只移除已經空了的資料夾。
    let left = list_items(rc, remote, from, true).unwrap_or_default();
    let files = left.iter().filter(|i| !i.is_dir).count();
    let mut dirs: Vec<&Item> = left.iter().filter(|i| i.is_dir).collect();
    dirs.sort_by_key(|i| std::cmp::Reverse(i.path.matches('/').count()));
    for d in dirs {
        let _ = rc.rc("operations/rmdir", json!({"fs": fs_of(remote), "remote": d.path}));
    }
    let _ = rc.rc("operations/rmdir", json!({"fs": fs_of(remote), "remote": from}));
    if files > 0 {
        return Err(ApiError::new(
            "partial",
            format!("有 {files} 個檔案沒有搬（目的地途中出現同名），還留在原處"),
        ));
    }
    Ok(())
}

pub fn rename(rc: &Rclone, remote: &str, path: &str, new_name: &str) -> Result<String, ApiError> {
    check_name(new_name)?;
    if path.is_empty() {
        return Err(ApiError::bad_args("帳號根目錄不能改名"));
    }
    if inside_recycle(path) {
        return Err(ApiError::new("in_recycle", "回收區裡的項目不能改名；要拿回來請用「還原」"));
    }
    let it = stat(rc, remote, path)?.ok_or_else(|| ApiError::new("not_found", "找不到"))?;
    let to = join(parent_of(path), new_name);
    if to == path {
        return Ok(to);
    }
    move_within(rc, remote, path, &to, it.is_dir)?;
    Ok(to)
}

/// 同一個資料夾裡沒被用過的名字（`a.txt` → `a (2).txt`）。
/// `dir/name` 沒人用就用它，有人用了才換成「name (2)」這種（不覆蓋）。
pub fn unused_name(rc: &Rclone, remote: &str, dir: &str, name: &str) -> Result<String, ApiError> {
    let want = join(dir, name);
    if stat(rc, remote, &want)?.is_none() {
        return Ok(want);
    }
    free_name(rc, remote, dir, name)
}

/// 已知 `name` 被占用時的替代名稱：「name (2)」、「name (3)」…第一個沒人用的。
pub fn free_name(rc: &Rclone, remote: &str, dir: &str, name: &str) -> Result<String, ApiError> {
    let taken: HashSet<String> = list_items(rc, remote, dir, false)
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.name)
        .collect();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2u32.. {
        let cand = format!("{stem} ({n}){ext}");
        if !taken.contains(&cand) {
            return Ok(join(dir, &cand));
        }
    }
    unreachable!()
}

/// 放進這個帳號的回收區：`.mc-recycle/<時間>/<原本的路徑>`。回傳回收區裡的路徑。
pub fn recycle(rc: &Rclone, remote: &str, path: &str, stamp: &str) -> Result<String, ApiError> {
    if path.is_empty() {
        return Err(ApiError::bad_args("帳號根目錄不能放進回收區"));
    }
    if inside_recycle(path) {
        return Err(ApiError::new("in_recycle", "這個項目已經在回收區裡了"));
    }
    let it = stat(rc, remote, path)?.ok_or_else(|| ApiError::new("not_found", "找不到（可能已經被移走）"))?;
    let base = format!("{RECYCLE_DIR}/{stamp}");
    let mut dest = join(&base, path);
    if stat(rc, remote, &dest)?.is_some() {
        dest = free_name(rc, remote, parent_of(&dest), name_of(&dest))?;
    }
    move_within(rc, remote, path, &dest, it.is_dir)?;
    Ok(dest)
}

/// `.mc-recycle/<時間>/<相對路徑>` → `<相對路徑>`。
pub fn restore_target(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let i = parts.iter().position(|c| *c == RECYCLE_DIR)?;
    if parts.len() < i + 3 {
        return None;
    }
    let mut out: Vec<&str> = parts[..i].to_vec();
    out.extend_from_slice(&parts[i + 2..]);
    Some(out.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_times_parse_with_fractions_and_offsets() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-11-07T07:00:31.579176382Z"), Some(1_794_034_831));
        assert_eq!(parse_rfc3339("2026-11-07T15:00:31+08:00"), Some(1_794_034_831));
        assert_eq!(parse_rfc3339("2000-02-29T12:00:00-01:30"), Some(951_831_000));
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59Z"), Some(-1));
        assert_eq!(parse_rfc3339("garbage"), None);
        assert_eq!(parse_rfc3339("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn restore_targets_strip_the_recycle_area_and_time() {
        assert_eq!(restore_target(".mc-recycle/20261107-000000/a/b.txt"), Some("a/b.txt".into()));
        assert_eq!(restore_target(".mc-recycle/20261107-000000"), None);
        assert_eq!(restore_target("a/b.txt"), None);
    }

    #[test]
    fn path_helpers() {
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("a", "b"), "a/b");
        assert_eq!(parent_of("a/b/c"), "a/b");
        assert_eq!(parent_of("a"), "");
        assert_eq!(name_of("a/b/c"), "c");
        assert!(inside_recycle(".mc-recycle/x"));
        assert!(!inside_recycle("x/.mc-recyclex"));
    }
}
