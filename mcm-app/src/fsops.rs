//! 本機檔案操作：列目錄、新增資料夾、改名、複製、放進回收區、從回收區還原。
//!
//! 規則（跟同步引擎同一套）：
//! - **沒有刪除。** 「刪除」＝搬進回收區（`.mc-recycle\<時間>\原本的路徑`），永久保留；覆蓋＝舊的先進回收區。
//! - 複製先寫成暫存檔（`.mcm-partial-*`），寫完 fsync、核對來源沒在途中被改、（預設）再讀一次核對 MD5，
//!   最後才用「不覆蓋」的方式放上正式名稱。正式名稱上不會出現寫到一半或沒驗證的內容。
//! - 改名一律不覆蓋：目的地已經有東西就失敗，不會蓋掉。
//! - 程式只會丟掉自己建的暫存檔。

use crate::error::{io_text, ApiError};
use crate::loc::{display, fs_path, Loc};
use crate::places;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const RECYCLE_DIR: &str = mcm::ignore::RECYCLE_DIR;
pub const PARTIAL_PREFIX: &str = ".mcm-partial-";
pub const MANIFEST: &str = ".mc-recycle-manifest.jsonl";
const BUF: usize = 1 << 20;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dir,
    File,
    Link,
    Other,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub hidden: bool,
    pub readonly: bool,
    /// 檔名不是有效的 Unicode：列出來讓你看到，但不能操作。
    pub bad_name: bool,
    /// 「此電腦」裡的磁碟機：完整路徑（一般項目是 `None`，路徑＝目前資料夾＋名字）。
    pub target: Option<String>,
    /// 磁碟機的總空間與剩餘空間。
    pub total: Option<u64>,
    pub free: Option<u64>,
}

#[derive(Serialize, Debug)]
pub struct Listing {
    pub loc: Loc,
    pub parent: Option<Loc>,
    pub entries: Vec<Entry>,
    pub warnings: Vec<String>,
    /// 目前在回收區裡面（介面顯示「還原」）。
    pub in_recycle: bool,
    pub free: Option<u64>,
    /// 這個資料夾在哪一顆碟（雲端是哪一個帳號）。拖放時「同一顆碟＝搬移、不同碟＝複製」用它判斷。
    pub volume: Option<String>,
}

/// 決定「這是不是同一版」用的大小與修改時間。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub mtime: Option<i64>,
}

pub fn secs(t: io::Result<SystemTime>) -> Option<i64> {
    let t = t.ok()?;
    Some(match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    })
}

pub fn stamp_of(md: &fs::Metadata) -> Stamp {
    Stamp {
        size: md.len(),
        mtime: secs(md.modified()),
    }
}

#[cfg(windows)]
fn hidden_attr(md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
    md.file_attributes() & 0x6 != 0
}

#[cfg(not(windows))]
fn hidden_attr(_md: &fs::Metadata) -> bool {
    false
}

fn is_hidden(name: &str, md: Option<&fs::Metadata>) -> bool {
    (!cfg!(windows) && name.starts_with('.')) || md.map(hidden_attr).unwrap_or(false)
}

pub fn inside_recycle(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == RECYCLE_DIR)
}

/// 列出一個資料夾。空字串＝「此電腦」。
pub fn list(path: &str, show_hidden: bool) -> Result<Listing, ApiError> {
    if path.is_empty() {
        return Ok(computer());
    }
    let p = fs_path(path);
    let rd = fs::read_dir(&p).map_err(|e| ApiError::io("讀不到這個資料夾", path, &e))?;
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for ent in rd {
        let ent = match ent {
            Ok(e) => e,
            Err(e) => {
                warnings.push(format!("有一個項目讀不到：{}", io_text(&e)));
                continue;
            }
        };
        let (name, bad_name) = match ent.file_name().into_string() {
            Ok(n) => (n, false),
            Err(os) => (os.to_string_lossy().into_owned(), true),
        };
        let ft = ent.file_type().ok();
        let is_link = ft.map(|t| t.is_symlink()).unwrap_or(false);
        let md = if is_link {
            fs::metadata(ent.path()).ok()
        } else {
            ent.metadata().ok()
        };
        let kind = match (is_link, md.as_ref()) {
            (true, _) => Kind::Link,
            (false, Some(m)) if m.is_dir() => Kind::Dir,
            (false, Some(m)) if m.is_file() => Kind::File,
            (false, Some(_)) => Kind::Other,
            (false, None) => {
                warnings.push(format!("讀不到「{name}」的資訊"));
                Kind::Other
            }
        };
        let hidden = is_hidden(&name, md.as_ref()) || name.starts_with(PARTIAL_PREFIX);
        if hidden && !show_hidden {
            continue;
        }
        entries.push(Entry {
            size: match kind {
                Kind::File => md.as_ref().map(|m| m.len()),
                _ => None,
            },
            mtime: md.as_ref().and_then(|m| secs(m.modified())),
            readonly: md
                .as_ref()
                .map(|m| m.permissions().readonly())
                .unwrap_or(false),
            name,
            kind,
            hidden,
            bad_name,
            target: None,
            total: None,
            free: None,
        });
    }
    let loc = Loc::local(path);
    let drives = places::drives();
    Ok(Listing {
        parent: loc.parent(),
        in_recycle: inside_recycle(&p),
        free: places::free_space_for(path, &drives),
        volume: volume_root(&p).map(|v| display(&v)),
        loc,
        entries,
        warnings,
    })
}

fn computer() -> Listing {
    let entries = places::drives()
        .into_iter()
        .map(|d| Entry {
            name: if d.label.is_empty() {
                d.path.clone()
            } else {
                format!("{} ({})", d.label, d.path.trim_end_matches(['\\', '/']))
            },
            kind: Kind::Dir,
            size: None,
            mtime: None,
            hidden: false,
            readonly: false,
            bad_name: false,
            target: Some(d.path.clone()),
            total: (d.total > 0).then_some(d.total),
            free: (d.total > 0).then_some(d.free),
        })
        .collect();
    Listing {
        loc: Loc::local(""),
        parent: None,
        entries,
        warnings: Vec::new(),
        in_recycle: false,
        free: None,
        volume: None,
    }
}

/// 名稱能不能在 Windows 上建出來（不能含 `\ / : * ? " < > |`、不能是 CON／NUL…、結尾不能是點或空白）。
pub fn check_name(name: &str) -> Result<(), ApiError> {
    use sync_core::names::{check_component_name, BadName};
    check_component_name(name).map_err(|b| {
        let why = match b {
            BadName::Empty => "名稱不能是空的".to_string(),
            BadName::DotComponent => "名稱不能是 . 或 ..".to_string(),
            BadName::InvalidChar(c) => format!("名稱不能含 {c:?}"),
            BadName::TrailingDotOrSpace => "名稱結尾不能是點或空白".to_string(),
            BadName::ReservedDeviceName => "這是 Windows 保留的名稱（CON、NUL、COM1…）".to_string(),
            BadName::TooLong => "名稱太長".to_string(),
        };
        ApiError::new("bad_name", why)
    })
}

pub fn make_dir(parent: &str, name: &str) -> Result<String, ApiError> {
    check_name(name)?;
    if parent.is_empty() {
        return Err(ApiError::bad_args("「此電腦」裡不能建資料夾"));
    }
    let target = fs_path(parent).join(name);
    fs::create_dir(&target).map_err(|e| ApiError::io("建不了資料夾", &display(&target), &e))?;
    Ok(display(&target))
}

/// 改名（同一個資料夾裡）。新名字已經被用了就失敗，不覆蓋。只差大小寫的改名也處理。
pub fn rename(path: &str, new_name: &str) -> Result<String, ApiError> {
    check_name(new_name)?;
    let src = fs_path(path);
    let parent = src
        .parent()
        .ok_or_else(|| ApiError::bad_args("根目錄不能改名"))?;
    if inside_recycle(&src) {
        return Err(ApiError::new(
            "in_recycle",
            "回收區裡的項目不能改名；要拿回來請用「還原」",
        ));
    }
    let old_name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if old_name == new_name {
        return Ok(display(&src));
    }
    let dst = parent.join(new_name);
    let fold = |s: &str| sync_core::names::fold(s);
    if fold(&old_name) == fold(new_name) && fs::symlink_metadata(&dst).is_ok() {
        // 只差大小寫：在不分大小寫的檔案系統上，新名字「已存在」其實就是它自己。先換成暫時的名字再換回來。
        let tmp = parent.join(format!("{PARTIAL_PREFIX}rename-{}", unique_suffix()));
        rename_no_replace(&src, &tmp).map_err(|e| e.into_api(path))?;
        if let Err(e) = rename_no_replace(&tmp, &dst) {
            let _ = rename_no_replace(&tmp, &src);
            return Err(e.into_api(path));
        }
        return Ok(display(&dst));
    }
    rename_no_replace(&src, &dst).map_err(|e| e.into_api(path))?;
    Ok(display(&dst))
}

#[derive(Debug)]
pub enum RenameErr {
    Exists,
    CrossDevice,
    Io(io::Error),
}

impl RenameErr {
    pub fn into_api(self, path: &str) -> ApiError {
        match self {
            RenameErr::Exists => ApiError::new("exists", "已經有同名的檔案或資料夾，沒有覆蓋"),
            RenameErr::CrossDevice => ApiError::new("cross_device", "不在同一顆碟上，不能直接改名"),
            RenameErr::Io(e) => ApiError::io("改名失敗", path, &e),
        }
    }

    pub fn text(&self) -> String {
        match self {
            RenameErr::Exists => "目的地已經有同名的項目".into(),
            RenameErr::CrossDevice => "不在同一顆碟上".into(),
            RenameErr::Io(e) => io_text(e),
        }
    }
}

fn is_cross_device(e: &io::Error) -> bool {
    match e.raw_os_error() {
        // EXDEV
        Some(18) if cfg!(unix) => true,
        // ERROR_NOT_SAME_DEVICE
        Some(17) if cfg!(windows) => true,
        _ => false,
    }
}

/// 改名／搬移，**絕不覆蓋**目的地。
///
/// 檔案：先建硬連結（目的地已存在就失敗，這一步是原子的），再拿掉原名——內容從頭到尾都在。
/// 不支援硬連結的檔案系統（FAT、exFAT）退回「確認目的地不存在後改名」。
/// 資料夾：確認目的地不存在後改名（Windows 不會用資料夾蓋掉資料夾；Linux 最多蓋掉一個空資料夾）。
pub fn rename_no_replace(src: &Path, dst: &Path) -> Result<(), RenameErr> {
    if fs::symlink_metadata(dst).is_ok() {
        return Err(RenameErr::Exists);
    }
    let md = fs::symlink_metadata(src).map_err(RenameErr::Io)?;
    if md.is_file() {
        match fs::hard_link(src, dst) {
            Ok(()) => {
                if let Err(e) = fs::remove_file(src) {
                    // 原名拿不掉（被占用）：把剛建的新名拿掉——它跟原名是同一份內容，不會掉資料。
                    if fs::remove_file(dst).is_err() {
                        return Err(RenameErr::Io(io::Error::new(
                            e.kind(),
                            format!(
                                "{}；目前同一份內容同時在 {} 與 {}，請自己留下一個",
                                io_text(&e),
                                display(src),
                                display(dst)
                            ),
                        )));
                    }
                    return Err(RenameErr::Io(e));
                }
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(RenameErr::Exists),
            Err(e) if is_cross_device(&e) => return Err(RenameErr::CrossDevice),
            Err(_) => {}
        }
        if fs::symlink_metadata(dst).is_ok() {
            return Err(RenameErr::Exists);
        }
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device(&e) => Err(RenameErr::CrossDevice),
        Err(e) => Err(RenameErr::Io(e)),
    }
}

/// 不會重複的短字串（暫存檔名用）。
pub fn unique_suffix() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(N.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.write_u32(std::process::id());
    format!("{:016x}", h.finish())
}

/// `dir` 裡沒被用過的名字：`報告.docx` → `報告 (2).docx`、`報告 (3).docx`…
pub fn free_name(dir: &Path, name: &str) -> PathBuf {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2u32.. {
        let cand = dir.join(format!("{stem} ({n}){ext}"));
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    unreachable!()
}

/// 自己建的暫存檔：沒被放上正式名稱就在離開時丟掉。
struct PartialGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for PartialGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub struct CopyHooks<'a> {
    /// 又寫了幾個位元組。
    pub progress: &'a mut dyn FnMut(u64),
    /// 每一塊之前呼叫；暫停時在裡面等，回傳 `false`＝取消。
    pub checkpoint: &'a mut dyn FnMut() -> bool,
    /// 目前階段（「驗證」）。
    pub status: &'a mut dyn FnMut(&str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CopyErr {
    Cancelled,
    Failed(String),
}

/// 取代目的地時：決定取代那一刻看到的目的地版本，以及回收區用的時間。
pub struct Replace<'a> {
    pub expect: Stamp,
    pub stamp: &'a str,
}

fn md5_file(p: &Path, hooks: &mut CopyHooks<'_>) -> Result<[u8; 16], CopyErr> {
    let mut f = File::open(p)
        .map_err(|e| CopyErr::Failed(format!("驗證時打不開暫存檔：{}", io_text(&e))))?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; BUF];
    loop {
        if !(hooks.checkpoint)() {
            return Err(CopyErr::Cancelled);
        }
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CopyErr::Failed(format!("驗證時讀取失敗：{}", io_text(&e)))),
        };
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// 把一般檔案 `src` 複製成 `dst`（`dst` 的上一層要已經存在）。
///
/// `replace` 為 `None` 時 `dst` 必須不存在；有值時，目的地現況要跟 `expect` 一樣，舊版先進回收區再放上新的。
/// 回傳寫入的位元組數。任何失敗都不會留下正式名稱上的半成品，也不會動到來源。
pub fn copy_file(
    src: &Path,
    dst: &Path,
    verify: bool,
    replace: Option<Replace<'_>>,
    hooks: &mut CopyHooks<'_>,
) -> Result<u64, CopyErr> {
    let fail = CopyErr::Failed;
    let md0 = fs::metadata(src).map_err(|e| fail(format!("讀不到來源：{}", io_text(&e))))?;
    if !md0.is_file() {
        return Err(fail("來源不是一般檔案".into()));
    }
    let dir = dst
        .parent()
        .ok_or_else(|| fail("目的地沒有上一層資料夾".into()))?;
    let partial = dir.join(format!("{PARTIAL_PREFIX}{}", unique_suffix()));
    let mut input = File::open(src).map_err(|e| fail(format!("打不開來源：{}", io_text(&e))))?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|e| fail(format!("無法在目的地建立暫存檔：{}", io_text(&e))))?;
    let mut guard = PartialGuard {
        path: partial.clone(),
        armed: true,
    };
    let mut h = Md5::new();
    let mut buf = vec![0u8; BUF];
    let mut total = 0u64;
    loop {
        if !(hooks.checkpoint)() {
            return Err(CopyErr::Cancelled);
        }
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(fail(format!("讀取來源失敗：{}", io_text(&e)))),
        };
        h.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| fail(format!("寫入目的地失敗：{}", io_text(&e))))?;
        total += n as u64;
        (hooks.progress)(n as u64);
    }
    out.sync_all().map_err(|e| {
        fail(format!(
            "寫入目的地失敗（無法確認寫到碟上）：{}",
            io_text(&e)
        ))
    })?;
    if let Ok(t) = md0.modified() {
        let _ = out.set_modified(t);
    }
    drop(out);
    drop(input);
    let src_hash: [u8; 16] = h.finalize().into();

    let md1 = fs::metadata(src).map_err(|e| fail(format!("讀不到來源：{}", io_text(&e))))?;
    if md1.len() != md0.len() || md1.modified().ok() != md0.modified().ok() || total != md0.len() {
        return Err(fail(
            "來源在複製途中被改動了；這次沒有完成，下次再試".into(),
        ));
    }
    if verify {
        (hooks.status)("verify");
        let got = md5_file(&partial, hooks)?;
        if got != src_hash {
            return Err(fail(
                "驗證失敗：寫進去的內容跟來源不一樣（磁碟或連線可能有問題），沒有放上去".into(),
            ));
        }
    }
    if let Some(r) = replace {
        match fs::symlink_metadata(dst) {
            Ok(m) => {
                if !m.is_file() || stamp_of(&m) != r.expect {
                    return Err(fail("目的地在你決定取代之後又被改過，沒有取代".into()));
                }
                recycle(dst, r.stamp)
                    .map_err(|m| fail(format!("舊版放不進回收區，沒有取代：{m}")))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(fail(format!("讀不到目的地：{}", io_text(&e)))),
        }
    }
    match rename_no_replace(&partial, dst) {
        Ok(()) => {
            guard.armed = false;
            Ok(total)
        }
        Err(RenameErr::Exists) => Err(fail("目的地在複製途中出現同名的項目，沒有覆蓋".into())),
        Err(e) => Err(fail(format!("放到正式名稱失敗：{}", e.text()))),
    }
}

/// 磁碟根目錄：Windows 看路徑開頭（`C:\`、`\\伺服器\分享\`）；其他系統往上找到換裝置的地方為止。
pub fn volume_root(p: &Path) -> Option<PathBuf> {
    let mut comps = p.components();
    if let Some(Component::Prefix(pre)) = comps.next() {
        let mut r = PathBuf::from(pre.as_os_str());
        r.push(std::path::MAIN_SEPARATOR_STR);
        return Some(r);
    }
    unix_mount_root(p)
}

#[cfg(unix)]
fn unix_mount_root(p: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dev = fs::symlink_metadata(p).ok()?.dev();
    let mut root = p.to_path_buf();
    let mut cur = p;
    while let Some(par) = cur.parent() {
        if fs::metadata(par).ok()?.dev() != dev {
            break;
        }
        root = par.to_path_buf();
        cur = par;
    }
    Some(root)
}

#[cfg(not(unix))]
fn unix_mount_root(_p: &Path) -> Option<PathBuf> {
    None
}

/// 回收區候選（依序）：最近一層已經有 `.mc-recycle` 的上層資料夾（同步根目錄、之前建過的磁碟根目錄）、
/// 磁碟根目錄、項目所在的資料夾。回傳（根，相對路徑）。
fn recycle_candidates(p: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut push = |root: &Path| {
        if let Ok(rel) = p.strip_prefix(root) {
            if !rel.as_os_str().is_empty() && !out.iter().any(|(r, _)| r == root) {
                out.push((root.to_path_buf(), rel.to_path_buf()));
            }
        }
    };
    let mut cur = p.parent();
    while let Some(dir) = cur {
        if dir.join(RECYCLE_DIR).is_dir() {
            push(dir);
            break;
        }
        cur = dir.parent();
    }
    if let Some(root) = volume_root(p) {
        push(&root);
    }
    if let Some(parent) = p.parent() {
        push(parent);
    }
    out
}

/// 把一個檔案或資料夾搬進回收區（同一顆碟，瞬間完成）。回傳它在回收區裡的位置。
pub fn recycle(p: &Path, stamp: &str) -> Result<PathBuf, String> {
    if inside_recycle(p) {
        return Err("這個項目已經在回收區裡了；回收區要自己用檔案總管清".into());
    }
    fs::symlink_metadata(p).map_err(|e| format!("讀不到：{}", io_text(&e)))?;
    let mut last_err = String::from("找不到可以放回收區的位置");
    for (root, rel) in recycle_candidates(p) {
        let base = root.join(RECYCLE_DIR).join(stamp);
        let mut dest = base.join(&rel);
        if fs::symlink_metadata(&dest).is_ok() {
            let name = dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let parent = dest
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| base.clone());
            dest = free_name(&parent, &name);
        }
        if let Some(parent) = dest.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                last_err = format!("建不了回收資料夾 {}：{}", display(parent), io_text(&e));
                continue;
            }
        }
        match rename_no_replace(p, &dest) {
            Ok(()) => {
                let _ = append_manifest(&base, p, &dest);
                return Ok(dest);
            }
            Err(RenameErr::Io(e)) if e.kind() != io::ErrorKind::PermissionDenied => {
                return Err(format!("搬不進回收區：{}", io_text(&e)));
            }
            Err(e) => last_err = format!("搬不進 {}：{}", display(&base), e.text()),
        }
    }
    Err(last_err)
}

fn append_manifest(base: &Path, from: &Path, to: &Path) -> io::Result<()> {
    let line = serde_json::json!({
        "from": display(from),
        "to": display(to),
        "at": secs(Ok(SystemTime::now())),
    });
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(base.join(MANIFEST))?;
    writeln!(f, "{line}")
}

/// 回收區裡的項目原本在哪裡：`<根>\.mc-recycle\<時間>\<相對路徑>` → `<根>\<相對路徑>`。
pub fn restore_target(p: &Path) -> Option<PathBuf> {
    let comps: Vec<Component> = p.components().collect();
    let i = comps.iter().position(|c| c.as_os_str() == RECYCLE_DIR)?;
    if comps.len() < i + 3 {
        return None;
    }
    if comps
        .last()
        .map(|c| c.as_os_str() == MANIFEST)
        .unwrap_or(false)
    {
        return None;
    }
    let mut root = PathBuf::new();
    for c in &comps[..i] {
        root.push(c.as_os_str());
    }
    let mut rel = PathBuf::new();
    for c in &comps[i + 2..] {
        rel.push(c.as_os_str());
    }
    Some(root.join(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop_hooks<'a>(
        p: &'a mut dyn FnMut(u64),
        c: &'a mut dyn FnMut() -> bool,
        s: &'a mut dyn FnMut(&str),
    ) -> CopyHooks<'a> {
        CopyHooks {
            progress: p,
            checkpoint: c,
            status: s,
        }
    }

    fn copy(src: &Path, dst: &Path, replace: Option<Replace<'_>>) -> Result<u64, CopyErr> {
        let (mut p, mut c, mut s) = (|_: u64| {}, || true, |_: &str| {});
        copy_file(
            src,
            dst,
            true,
            replace,
            &mut noop_hooks(&mut p, &mut c, &mut s),
        )
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn listing_shows_files_and_folders_with_sizes() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a.txt"), b"hello").unwrap();
        fs::create_dir(t.path().join("sub")).unwrap();
        fs::write(t.path().join(".hidden"), b"x").unwrap();
        let l = list(&display(t.path()), false).unwrap();
        let mut got: Vec<(String, Kind, Option<u64>)> = l
            .entries
            .iter()
            .map(|e| (e.name.clone(), e.kind, e.size))
            .collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            got,
            vec![
                ("a.txt".into(), Kind::File, Some(5)),
                ("sub".into(), Kind::Dir, None)
            ]
        );
        assert_eq!(list(&display(t.path()), true).unwrap().entries.len(), 3);
        assert!(list(&display(&t.path().join("nope")), false).is_err());
    }

    #[test]
    fn the_computer_lists_drives_with_full_paths() {
        let l = list("", false).unwrap();
        assert!(l.entries.iter().all(|e| e.target.is_some()));
        assert_eq!(l.parent, None);
    }

    #[test]
    fn new_folders_and_renames_never_overwrite() {
        let t = tempfile::tempdir().unwrap();
        let root = display(t.path());
        let d = make_dir(&root, "新資料夾").unwrap();
        assert!(Path::new(&d).is_dir());
        assert_eq!(make_dir(&root, "新資料夾").unwrap_err().code, "exists");
        assert_eq!(make_dir(&root, "a:b").unwrap_err().code, "bad_name");
        assert_eq!(make_dir(&root, "NUL").unwrap_err().code, "bad_name");
        fs::write(t.path().join("x.txt"), b"x").unwrap();
        fs::write(t.path().join("y.txt"), b"y").unwrap();
        let x = display(&t.path().join("x.txt"));
        assert_eq!(rename(&x, "y.txt").unwrap_err().code, "exists");
        assert_eq!(fs::read(t.path().join("y.txt")).unwrap(), b"y");
        let z = rename(&x, "z.txt").unwrap();
        assert_eq!(fs::read(&z).unwrap(), b"x");
        let up = rename(&z, "Z.txt").unwrap();
        assert!(up.ends_with("Z.txt"));
        assert_eq!(fs::read(&up).unwrap(), b"x");
    }

    #[test]
    fn rename_no_replace_refuses_existing_targets_for_files_and_folders() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a"), b"a").unwrap();
        fs::write(t.path().join("b"), b"b").unwrap();
        assert!(matches!(
            rename_no_replace(&t.path().join("a"), &t.path().join("b")),
            Err(RenameErr::Exists)
        ));
        fs::create_dir(t.path().join("d1")).unwrap();
        fs::create_dir(t.path().join("d2")).unwrap();
        fs::write(t.path().join("d2/keep"), b"k").unwrap();
        assert!(matches!(
            rename_no_replace(&t.path().join("d1"), &t.path().join("d2")),
            Err(RenameErr::Exists)
        ));
        rename_no_replace(&t.path().join("a"), &t.path().join("c")).unwrap();
        assert_eq!(names(t.path()), vec!["b", "c", "d1", "d2"]);
    }

    #[test]
    fn a_copy_is_verified_keeps_the_time_and_leaves_no_temp_file() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src.bin");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &data).unwrap();
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::create_dir(t.path().join("out")).unwrap();
        let dst = t.path().join("out/copy.bin");
        assert_eq!(copy(&src, &dst, None).unwrap(), data.len() as u64);
        assert_eq!(fs::read(&dst).unwrap(), data);
        assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), old);
        assert_eq!(names(&t.path().join("out")), vec!["copy.bin"]);
        // 目的地已經有東西：不覆蓋。
        fs::write(&src, b"new").unwrap();
        assert!(matches!(copy(&src, &dst, None), Err(CopyErr::Failed(_))));
        assert_eq!(fs::read(&dst).unwrap(), data);
        assert_eq!(names(&t.path().join("out")), vec!["copy.bin"]);
    }

    #[test]
    fn replacing_moves_the_old_version_to_the_recycle_area() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join(RECYCLE_DIR)).unwrap();
        let src = t.path().join("new.txt");
        let dst = t.path().join("doc.txt");
        fs::write(&src, b"new version").unwrap();
        fs::write(&dst, b"old version").unwrap();
        let expect = stamp_of(&fs::metadata(&dst).unwrap());
        copy(
            &src,
            &dst,
            Some(Replace {
                expect,
                stamp: "20261107-000000",
            }),
        )
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new version");
        let old = t
            .path()
            .join(RECYCLE_DIR)
            .join("20261107-000000")
            .join("doc.txt");
        assert_eq!(fs::read(old).unwrap(), b"old version");
    }

    #[test]
    fn replacing_a_target_that_changed_after_the_decision_does_nothing() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("new.txt");
        let dst = t.path().join("doc.txt");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        let mut expect = stamp_of(&fs::metadata(&dst).unwrap());
        expect.size += 1; // 假裝決定時看到的是另一版
        let r = copy(&src, &dst, Some(Replace { expect, stamp: "s" }));
        assert!(matches!(r, Err(CopyErr::Failed(_))));
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        assert!(!t.path().join(RECYCLE_DIR).exists());
        assert_eq!(names(t.path()), vec!["doc.txt", "new.txt"]);
    }

    #[test]
    fn cancelling_a_copy_leaves_nothing_behind() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("big");
        fs::write(&src, vec![7u8; 5_000_000]).unwrap();
        fs::create_dir(t.path().join("out")).unwrap();
        let mut calls = 0;
        let (mut p, mut s) = (|_: u64| {}, |_: &str| {});
        let mut c = || {
            calls += 1;
            calls < 3
        };
        let r = copy_file(
            &src,
            &t.path().join("out/big"),
            true,
            None,
            &mut noop_hooks(&mut p, &mut c, &mut s),
        );
        assert_eq!(r, Err(CopyErr::Cancelled));
        assert!(names(&t.path().join("out")).is_empty());
    }

    #[test]
    fn recycling_goes_to_the_nearest_recycle_area_and_can_be_restored() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join(RECYCLE_DIR)).unwrap();
        fs::create_dir_all(t.path().join("a/b")).unwrap();
        let f = t.path().join("a/b/file.txt");
        fs::write(&f, b"precious").unwrap();
        let r = recycle(&f, "20261107-010203").unwrap();
        assert_eq!(
            r,
            t.path()
                .join(RECYCLE_DIR)
                .join("20261107-010203")
                .join("a/b/file.txt")
        );
        assert!(!f.exists());
        assert_eq!(fs::read(&r).unwrap(), b"precious");
        assert!(t
            .path()
            .join(RECYCLE_DIR)
            .join("20261107-010203")
            .join(MANIFEST)
            .exists());
        assert_eq!(restore_target(&r), Some(f.clone()));
        // 回收區裡的東西不能再回收。
        assert!(recycle(&r, "x").is_err());
        // 同一秒回收同一個路徑兩次：第二個加 (2)。
        fs::write(&f, b"again").unwrap();
        let r2 = recycle(&f, "20261107-010203").unwrap();
        assert!(r2.ends_with("file (2).txt"), "{r2:?}");
        assert_eq!(fs::read(&r2).unwrap(), b"again");
    }

    #[test]
    fn folders_are_recycled_whole() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join(RECYCLE_DIR)).unwrap();
        fs::create_dir_all(t.path().join("dir/sub")).unwrap();
        fs::write(t.path().join("dir/sub/x"), b"x").unwrap();
        let r = recycle(&t.path().join("dir"), "s").unwrap();
        assert_eq!(fs::read(r.join("sub/x")).unwrap(), b"x");
        assert!(!t.path().join("dir").exists());
    }

    #[test]
    fn restore_targets_need_a_time_folder_and_an_item() {
        let base = Path::new("/r/.mc-recycle");
        assert_eq!(restore_target(&base.join("t")), None);
        assert_eq!(restore_target(&base.join("t").join(MANIFEST)), None);
        assert_eq!(
            restore_target(&base.join("t/x/y.txt")),
            Some(PathBuf::from("/r/x/y.txt"))
        );
        assert_eq!(restore_target(Path::new("/r/x")), None);
    }

    #[test]
    fn free_names_count_up() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("a.txt"), b"").unwrap();
        fs::write(t.path().join("a (2).txt"), b"").unwrap();
        assert_eq!(free_name(t.path(), "a.txt"), t.path().join("a (3).txt"));
        assert_eq!(free_name(t.path(), "noext"), t.path().join("noext (2)"));
        assert_eq!(free_name(t.path(), ".env"), t.path().join(".env (2)"));
    }

    #[test]
    fn volume_roots_on_this_system_contain_the_path() {
        let t = tempfile::tempdir().unwrap();
        let r = volume_root(t.path()).unwrap();
        assert!(t.path().starts_with(&r));
    }
}
