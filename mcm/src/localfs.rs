//! 本機資料夾後端：核心 [`Store`] 契約在真實檔案系統上的實作。
//!
//! 每一條契約怎麼落地：
//! 1. **讀不到 ≠ 不存在。** 根目錄不在、資料夾列不出來 → `list` 回 `Err`（整輪中止，零動作）。
//!    單一檔案讀不了（被鎖住、權限）→ 那個路徑記成「模糊」（`Listing::ambiguous`）：留在結果裡、
//!    規劃時原封不動、只列問題，**不會**被讀成「對面刪了」。符號連結、特殊檔案、不是有效 Unicode 的檔名同理。
//! 2. **沒有刪除。** `recycle` 是有條件的改名：先確認現況和 `expect` 完全相同，改名進
//!    `.mc-recycle/<時間戳>/`，改名之後再用「改名前一刻的大小與完整精度修改時間」複驗一次；
//!    不符就改回去（原位已經有新檔就留在回收區，不會覆蓋任何人的檔案）。
//! 3. **暫存 → 驗證 → 放到正式路徑。** 暫存檔在根目錄下 `.mc-staging-<id>`（同一個檔案系統，改名瞬間完成）。
//!    `commit` 用硬連結放上去——目的已有檔案時硬連結會失敗，所以**不可能覆蓋**使用者剛建的檔案
//!    （Windows 的 `rename` 會默默覆蓋，不能直接用）。檔案系統不支援硬連結時，先用 `create_new` 佔位再改名。
//! 4. 真移除（`release_verified`）只有樞紐用，這裡不支援。
//!
//! 修改時間用秒（向下取整）進指紋；快取與回收的複驗用完整精度。
//! 雜湊在列表時就算好（有快取，見 [`crate::hashcache`]）。

use crate::backend::Backend;
use crate::hashcache::HashCache;
use crate::hashing::{hash_file, MultiHasher};
use crate::ignore::{IgnoreRules, RECYCLE_DIR, STAGING_PREFIX};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use sync_core::model::{Fingerprint, HashKind};
use sync_core::store::{Listing, StagingId, Store, StoreError, StoreResult};
use sync_core::sync::hub::MoveProof;

/// 資料夾層數上限。超過多半是連結造成的循環；回 `Err`（整輪中止）而不是無限走下去。
const MAX_DEPTH: usize = 200;

/// 掃描統計（診斷與測試用）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// 這次讀整個檔案算雜湊的次數。
    pub hashed: u64,
    /// 這次沿用快取的次數。
    pub cached: u64,
}

pub struct LocalStore {
    label: String,
    root: PathBuf,
    kinds: Vec<HashKind>,
    rules: IgnoreRules,
    cache: HashCache,
    cache_path: Option<PathBuf>,
    recycle_stamp: String,
    warnings: Vec<String>,
    leftovers: Vec<String>,
    stats: ScanStats,
}

fn io_err(e: io::Error) -> StoreError {
    StoreError::Io(e.to_string())
}

fn io_ctx(what: &str, p: &Path, e: io::Error) -> StoreError {
    StoreError::Io(format!("{what} {}: {e}", display_path(p)))
}

/// 給人看的路徑：拿掉 Windows 的 `\\?\` 前綴。
pub fn display_path(p: &Path) -> String {
    let s = p.display().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_string(),
        None => s,
    }
}

/// 修改時間（秒，向下取整）。
fn mtime_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => {
            let d = e.duration();
            let s = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
            if d.subsec_nanos() > 0 {
                -s - 1
            } else {
                -s
            }
        }
    }
}

/// 修改時間（奈秒），超出範圍就夾在邊界上。快取用。
fn mtime_nanos(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos())
            .map(|n| -n)
            .unwrap_or(i64::MIN),
    }
}

fn secs_to_systime(s: i64) -> Option<SystemTime> {
    if s >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(s as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(s.unsigned_abs()))
    }
}

fn now_secs() -> i64 {
    mtime_secs(SystemTime::now())
}

/// UTC 的 `YYYYMMDD-HHMMSS`（Howard Hinnant 的 civil_from_days）。回收區資料夾用它命名。
pub fn utc_stamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// 把 `src` 移到 `dest`，`dest` 已有東西就失敗（`AlreadyExists`），絕不覆蓋。
/// 回傳 `true`＝`src` 這個名字也已經拿掉；`false`＝`dest` 已經放好，但 `src` 沒能拿掉（兩個名字指向同一份內容）。
fn move_no_replace(src: &Path, dest: &Path) -> io::Result<bool> {
    match fs::hard_link(src, dest) {
        Ok(()) => Ok(fs::remove_file(src).is_ok()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            // 不支援硬連結（FAT／exFAT／部分網路磁碟）：先用 create_new 佔位（已存在就失敗），再改名蓋過佔位的空檔。
            drop(OpenOptions::new().write(true).create_new(true).open(dest)?);
            match fs::rename(src, dest) {
                Ok(()) => Ok(true),
                Err(e) => {
                    // 佔位的空檔是我們剛建的，拿掉它（只在它真的是空的時候）。
                    if fs::metadata(dest).map(|m| m.len() == 0).unwrap_or(false) {
                        let _ = fs::remove_file(dest);
                    }
                    Err(e)
                }
            }
        }
    }
}

impl LocalStore {
    /// `label`：給人看的名字（訊息裡用）。`kinds`：這個後端要算的雜湊種類（要和對面能比的種類一致）。
    pub fn new(
        label: &str,
        root: PathBuf,
        kinds: Vec<HashKind>,
        rules: IgnoreRules,
    ) -> Result<LocalStore, String> {
        MultiHasher::new(&kinds)?;
        let cache = HashCache::new(&kinds);
        Ok(LocalStore {
            label: label.to_string(),
            root,
            kinds,
            rules,
            cache,
            cache_path: None,
            recycle_stamp: utc_stamp(now_secs()),
            warnings: Vec::new(),
            leftovers: Vec::new(),
            stats: ScanStats::default(),
        })
    }

    pub fn with_cache(mut self, cache: HashCache) -> LocalStore {
        self.cache = cache;
        self
    }

    /// 雜湊快取放在這個檔案：現在讀進來，`flush` 時寫回去。
    pub fn with_cache_file(mut self, path: PathBuf) -> LocalStore {
        self.cache = HashCache::load(&path, &self.kinds);
        self.cache_path = Some(path);
        self
    }

    pub fn save_cache(&mut self, path: &Path) -> io::Result<()> {
        self.cache.save(path)
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn stats(&self) -> ScanStats {
        self.stats
    }

    /// 回收區資料夾（`<root>/.mc-recycle/<時間戳>`）。同一次執行的回收都放在同一個時間戳底下。
    pub fn recycle_root(&self) -> PathBuf {
        self.root.join(RECYCLE_DIR).join(&self.recycle_stamp)
    }

    pub fn set_recycle_stamp(&mut self, stamp: &str) {
        self.recycle_stamp = stamp.to_string();
    }

    fn staging_path(&self, id: &StagingId) -> PathBuf {
        self.root.join(id.to_string())
    }

    /// 契約路徑（用 `/` 分層）→ 檔案系統路徑。不安全的路徑一律拒絕：這是呼叫端的 bug，不是 I/O 錯誤。
    fn resolve(&self, rel: &str) -> StoreResult<PathBuf> {
        let bad = || StoreError::ContractViolation(format!("不安全的路徑 {rel:?}"));
        if rel.is_empty() {
            return Err(bad());
        }
        let mut p = self.root.clone();
        for (i, c) in rel.split('/').enumerate() {
            if c.is_empty()
                || c == "."
                || c == ".."
                || c.contains('\0')
                || (cfg!(windows) && (c.contains('\\') || c.contains(':')))
            {
                return Err(bad());
            }
            // 根目錄下我們自己的地盤，同步內容不准寫進去。
            if i == 0 && (c.eq_ignore_ascii_case(RECYCLE_DIR) || c.starts_with(STAGING_PREFIX)) {
                return Err(bad());
            }
            p.push(c);
        }
        Ok(p)
    }

    /// 指紋：先看快取，沒有（或不可信）才讀整個檔案。
    fn fp_for(&mut self, rel: &str, abs: &Path, md: &fs::Metadata) -> io::Result<Fingerprint> {
        let modified = md.modified()?;
        let size = md.len();
        let ns = mtime_nanos(modified);
        let mtime = mtime_secs(modified);
        if let Some(hashes) = self.cache.lookup(rel, size, ns) {
            self.stats.cached += 1;
            return Ok(Fingerprint {
                size,
                mtime,
                hashes,
            });
        }
        let hashed_at = now_secs();
        let (n, hashes) = hash_file(abs, &self.kinds)?;
        if n != size {
            return Err(io::Error::other("檔案在讀取當中被改動"));
        }
        self.stats.hashed += 1;
        self.cache.insert(rel, size, ns, hashed_at, hashes.clone());
        Ok(Fingerprint {
            size,
            mtime,
            hashes,
        })
    }

    fn recycle_dest(&self, rel: &str) -> io::Result<PathBuf> {
        let mut dest = self.recycle_root();
        for c in rel.split('/') {
            dest.push(c);
        }
        if fs::symlink_metadata(&dest).is_err() {
            return Ok(dest);
        }
        // 同一次執行裡同一個路徑被回收第二次：名字加 .~N，兩份都留著。
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for n in 1..10_000 {
            let cand = dest.with_file_name(format!("{name}.~{n}"));
            if fs::symlink_metadata(&cand).is_err() {
                return Ok(cand);
            }
        }
        Err(io::Error::other("回收區裡同名的版本太多"))
    }

    /// `recycle` 的本體。`before_move` 在「確認現況＝預期」和「改名」之間執行，測試用它模擬使用者剛好在這個空檔動手。
    fn recycle_inner(
        &mut self,
        path: &str,
        expect: Option<&Fingerprint>,
        before_move: &mut dyn FnMut(),
    ) -> StoreResult<()> {
        let abs = self.resolve(path)?;
        let md = match fs::symlink_metadata(&abs) {
            Ok(m) => m,
            // 不存在視為已完成，讓重試安全（重試時若使用者已建了新檔，下面的比對會擋下）。
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_ctx("無法讀取", &abs, e)),
        };
        if !md.is_file() {
            // 該路徑現在是資料夾或連結，不是我們看過的那個檔案。
            return Err(StoreError::Ambiguous);
        }
        let Some(expect) = expect else {
            // 預期這裡沒東西，卻有東西。
            return Err(StoreError::ChangedSinceVerified);
        };
        let before_len = md.len();
        let before_mtime = md.modified().map_err(io_err)?;
        let now_fp = self
            .fp_for(path, &abs, &md)
            .map_err(|e| io_ctx("無法讀取", &abs, e))?;
        if &now_fp != expect {
            return Err(StoreError::ChangedSinceVerified);
        }

        before_move();

        let dest = self.recycle_dest(path).map_err(io_err)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_ctx("無法建立回收資料夾", parent, e))?;
        }
        fs::rename(&abs, &dest).map_err(|e| io_ctx("無法搬進回收區", &abs, e))?;

        // 改名之後複驗：改名前一刻的大小與完整精度修改時間。
        let intact = fs::symlink_metadata(&dest)
            .map(|m| {
                m.is_file() && m.len() == before_len && m.modified().ok() == Some(before_mtime)
            })
            .unwrap_or(false);
        if intact {
            return Ok(());
        }
        // 空檔裡被改了：放回原位。原位已經有新檔就不動它，被搬走的那一版留在回收區（資料都還在）。
        match move_no_replace(&dest, &abs) {
            Ok(_) | Err(_) => Err(StoreError::ChangedSinceVerified),
        }
    }
}

impl Store for LocalStore {
    fn list(&mut self) -> StoreResult<Listing> {
        self.warnings.clear();
        self.leftovers.clear();
        self.stats = ScanStats::default();
        match fs::metadata(&self.root) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(StoreError::Io(format!(
                    "{} 不是資料夾",
                    display_path(&self.root)
                )))
            }
            Err(e) => return Err(io_ctx("找不到同步資料夾", &self.root.clone(), e)),
        }

        let mut out = Listing::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<(PathBuf, String, usize)> = vec![(self.root.clone(), String::new(), 0)];
        while let Some((dir, prefix, depth)) = stack.pop() {
            if depth > MAX_DEPTH {
                return Err(StoreError::Io(format!(
                    "資料夾層數超過 {MAX_DEPTH}（可能是連結造成的循環）：{}",
                    display_path(&dir)
                )));
            }
            let rd = fs::read_dir(&dir).map_err(|e| {
                StoreError::Io(format!(
                    "無法列出資料夾 {}: {e}（可以用 --exclude 排除它）",
                    display_path(&dir)
                ))
            })?;
            for entry in rd {
                let entry = entry.map_err(|e| io_ctx("列出資料夾時出錯", &dir, e))?;
                let name_os = entry.file_name();
                let Some(name) = name_os.to_str() else {
                    self.warnings.push(format!(
                        "略過檔名不是有效 Unicode 的項目：{}",
                        entry.path().to_string_lossy()
                    ));
                    continue;
                };
                let rel = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                let ft = entry
                    .file_type()
                    .map_err(|e| io_ctx("無法讀取", &entry.path(), e))?;
                if depth == 0 && ft.is_file() && name.starts_with(STAGING_PREFIX) {
                    self.leftovers.push(name.to_string());
                }
                if ft.is_dir() {
                    if self.rules.is_ignored(&rel, true) {
                        continue;
                    }
                    stack.push((entry.path(), rel, depth + 1));
                    continue;
                }
                if self.rules.is_ignored(&rel, false) {
                    continue;
                }
                seen.insert(rel.clone());
                if !ft.is_file() {
                    // 符號連結、特殊檔案：不同步，也不能當成不存在。
                    self.warnings
                        .push(format!("不同步（符號連結或特殊檔案）：{rel}"));
                    out.mark_ambiguous(rel);
                    continue;
                }
                let md = match entry.metadata() {
                    Ok(m) => m,
                    Err(e) => {
                        self.warnings.push(format!("讀不了：{rel}（{e}）"));
                        out.mark_ambiguous(rel);
                        continue;
                    }
                };
                match self.fp_for(&rel, &entry.path(), &md) {
                    Ok(fp) => out.push(rel, fp),
                    Err(e) => {
                        self.warnings.push(format!("讀不了：{rel}（{e}）"));
                        out.mark_ambiguous(rel);
                    }
                }
            }
        }
        self.cache.retain_paths(|p| seen.contains(p));
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> StoreResult<Option<Fingerprint>> {
        let abs = self.resolve(path)?;
        let md = match fs::symlink_metadata(&abs) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_ctx("無法讀取", &abs, e)),
        };
        if !md.is_file() {
            return Err(StoreError::Ambiguous);
        }
        self.fp_for(path, &abs, &md)
            .map(Some)
            .map_err(|e| io_ctx("無法讀取", &abs, e))
    }

    fn read(&mut self, path: &str) -> StoreResult<Vec<u8>> {
        let abs = self.resolve(path)?;
        fs::read(&abs).map_err(|e| io_ctx("無法讀取", &abs, e))
    }

    fn stage(&mut self, id: &StagingId, bytes: &[u8], mtime: i64) -> StoreResult<()> {
        let mut cur = io::Cursor::new(bytes);
        self.stage_stream(id, &mut cur, mtime).map(|_| ())
    }

    fn stat_staged(&mut self, id: &StagingId) -> StoreResult<Option<Fingerprint>> {
        let p = self.staging_path(id);
        let md = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_ctx("無法讀取暫存檔", &p, e)),
        };
        if !md.is_file() {
            return Err(StoreError::Io(format!(
                "暫存檔位置上不是一般檔案：{}",
                display_path(&p)
            )));
        }
        // 暫存檔一律重新讀過算雜湊：重開機之後要靠它判斷「這份寫完了沒、對不對」，不能信快取。
        let (n, hashes) =
            hash_file(&p, &self.kinds).map_err(|e| io_ctx("無法讀取暫存檔", &p, e))?;
        let mtime = md.modified().map_err(io_err)?;
        Ok(Some(Fingerprint {
            size: n,
            mtime: mtime_secs(mtime),
            hashes,
        }))
    }

    fn commit(&mut self, id: &StagingId, path: &str) -> StoreResult<()> {
        let staging = self.staging_path(id);
        let dest = self.resolve(path)?;
        match fs::symlink_metadata(&staging) {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                return Err(StoreError::Io(format!(
                    "暫存檔位置上不是一般檔案：{}",
                    display_path(&staging)
                )))
            }
            Err(e) => return Err(io_ctx("暫存檔不見了", &staging, e)),
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_ctx("無法建立資料夾", parent, e))?;
        }
        match move_no_replace(&staging, &dest) {
            // 目的已經放好；暫存名沒能拿掉的話，留著（會列在 staging_leftovers，由使用者確認）。
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(StoreError::AlreadyExists),
            Err(e) => Err(io_ctx("無法放到正式路徑", &dest, e)),
        }
    }

    fn discard_staged(&mut self, id: &StagingId) -> StoreResult<()> {
        let p = self.staging_path(id);
        match fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_ctx("無法丟掉暫存檔", &p, e)),
        }
    }

    fn recycle(&mut self, path: &str, expect: Option<&Fingerprint>) -> StoreResult<()> {
        self.recycle_inner(path, expect, &mut || {})
    }

    fn release_verified(&mut self, _proof: MoveProof) -> StoreResult<()> {
        Err(StoreError::ContractViolation(
            "本機資料夾後端不做樞紐移出（一般同步沒有這個動作）".into(),
        ))
    }
}

impl Backend for LocalStore {
    fn hash_kinds(&self) -> &[HashKind] {
        &self.kinds
    }

    fn open_read(&mut self, path: &str) -> StoreResult<Box<dyn Read>> {
        let abs = self.resolve(path)?;
        let f = File::open(&abs).map_err(|e| io_ctx("無法開啟", &abs, e))?;
        Ok(Box::new(f))
    }

    fn stage_stream(
        &mut self,
        id: &StagingId,
        src: &mut dyn Read,
        mtime: i64,
    ) -> StoreResult<Fingerprint> {
        let p = self.staging_path(id);
        let when = secs_to_systime(mtime)
            .ok_or_else(|| StoreError::Io(format!("修改時間超出範圍：{mtime}")))?;
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&p)
            .map_err(|e| io_ctx("無法建立暫存檔", &p, e))?;
        let mut hasher = MultiHasher::new(&self.kinds).map_err(StoreError::Io)?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        loop {
            let n = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_ctx("讀取來源時出錯，暫存檔寫到一半", &p, e)),
            };
            f.write_all(&buf[..n])
                .map_err(|e| io_ctx("寫入暫存檔失敗", &p, e))?;
            hasher.update(&buf[..n]);
            total += n as u64;
        }
        f.flush().map_err(|e| io_ctx("寫入暫存檔失敗", &p, e))?;
        f.set_modified(when)
            .map_err(|e| io_ctx("無法設定修改時間", &p, e))?;
        f.sync_all()
            .map_err(|e| io_ctx("暫存檔沒能寫到磁碟", &p, e))?;
        Ok(Fingerprint {
            size: total,
            mtime,
            hashes: hasher.finish(),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.cache_path.clone() {
            Some(p) => self.cache.save(&p),
            None => Ok(()),
        }
    }

    fn scan_warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }

    fn staging_leftovers(&self) -> Vec<String> {
        self.leftovers.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use sync_core::model::Match;

    fn store(dir: &Path) -> LocalStore {
        LocalStore::new(
            "T",
            dir.to_path_buf(),
            vec![HashKind::Md5],
            IgnoreRules::default(),
        )
        .unwrap()
    }

    fn put(dir: &Path, rel: &str, bytes: &[u8]) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }

    fn set_mtime(dir: &Path, rel: &str, secs: i64) {
        let f = OpenOptions::new().write(true).open(dir.join(rel)).unwrap();
        f.set_modified(secs_to_systime(secs).unwrap()).unwrap();
    }

    fn id(n: u64) -> StagingId {
        StagingId::from_serial(n)
    }

    // ---- 小工具 ----

    #[test]
    fn utc_stamp_matches_known_instants() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(86_399), "19700101-235959");
        assert_eq!(utc_stamp(-1), "19691231-235959");
        assert_eq!(utc_stamp(1_000_000_000), "20010909-014640");
        assert_eq!(utc_stamp(951_782_400), "20000229-000000", "閏日");
        assert_eq!(utc_stamp(4_102_444_800), "21000101-000000");
        assert_eq!(utc_stamp(1_782_864_000), "20260701-000000");
    }

    #[test]
    fn time_conversions_floor_and_round_trip() {
        let t = UNIX_EPOCH + Duration::new(100, 999_999_999);
        assert_eq!(mtime_secs(t), 100);
        let before = UNIX_EPOCH - Duration::new(0, 500_000_000);
        assert_eq!(mtime_secs(before), -1, "-0.5 秒向下取整是 -1");
        let exact = UNIX_EPOCH - Duration::new(2, 0);
        assert_eq!(mtime_secs(exact), -2);
        for s in [-5i64, 0, 7, 1_700_000_000] {
            assert_eq!(mtime_secs(secs_to_systime(s).unwrap()), s);
        }
    }

    #[test]
    fn display_path_strips_the_verbatim_prefix() {
        assert_eq!(display_path(Path::new(r"\\?\C:\Users\me")), r"C:\Users\me");
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\srv\share")),
            r"\\srv\share"
        );
        assert_eq!(display_path(Path::new("/tmp/x")), "/tmp/x");
    }

    // ---- 路徑安全 ----

    #[test]
    fn resolve_refuses_anything_that_could_leave_the_root_or_enter_our_own_area() {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        for bad in [
            "",
            "/",
            "a//b",
            "/a",
            "a/",
            ".",
            "..",
            "a/../b",
            "../x",
            "a/./b",
            "x\0y",
            ".mc-recycle/x",
            ".MC-RECYCLE/x",
            ".mc-staging-0000000000000001",
        ] {
            assert!(
                matches!(s.resolve(bad), Err(StoreError::ContractViolation(_))),
                "{bad:?}"
            );
        }
        assert!(s.resolve("a/b.txt").is_ok());
        assert!(
            s.resolve("sub/.mc-recycle").is_ok(),
            "只有根目錄下是我們的地盤"
        );
    }

    // ---- 列表 ----

    #[test]
    fn list_returns_every_regular_file_with_size_mtime_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "a.txt", b"abc");
        put(dir.path(), "d/e/f.bin", b"");
        set_mtime(dir.path(), "a.txt", 1_000_000);
        let mut s = store(dir.path());
        let l = s.list().unwrap();
        assert_eq!(l.entries().len(), 2);
        assert!(l.ambiguous().is_empty());
        let a = &l.entries()["a.txt"];
        assert_eq!((a.size, a.mtime), (3, 1_000_000));
        assert_eq!(a.hashes.len(), 1);
        assert_eq!(a.hashes[0].digest, 0x9001_5098_3cd2_4fb0);
        assert_eq!(l.entries()["d/e/f.bin"].size, 0);
        assert_eq!(s.stat("a.txt").unwrap().as_ref(), Some(a));
    }

    #[test]
    fn list_hides_our_own_files_and_the_ignored_ones() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "keep.txt", b"1");
        put(dir.path(), ".mc-recycle/20260101-000000/old.txt", b"old");
        put(dir.path(), ".mc-staging-0000000000000007", b"half");
        put(dir.path(), "Thumbs.db", b"junk");
        put(dir.path(), "skip/me.txt", b"x");
        let mut s = LocalStore::new(
            "T",
            dir.path().to_path_buf(),
            vec![HashKind::Md5],
            IgnoreRules::new(&["skip/"]),
        )
        .unwrap();
        let l = s.list().unwrap();
        assert_eq!(l.entries().keys().collect::<Vec<_>>(), vec!["keep.txt"]);
        assert_eq!(
            s.staging_leftovers(),
            vec![".mc-staging-0000000000000007".to_string()]
        );
    }

    #[test]
    fn a_missing_or_non_directory_root_is_a_failed_scan_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = store(&dir.path().join("not-there"));
        assert!(matches!(s.list(), Err(StoreError::Io(_))));
        put(dir.path(), "f", b"x");
        let mut s = store(&dir.path().join("f"));
        assert!(matches!(s.list(), Err(StoreError::Io(_))));
        // 對照：存在的空資料夾是成功的空列表。
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let l = store(&empty).list().unwrap();
        assert!(l.entries().is_empty() && l.ambiguous().is_empty());
    }

    #[test]
    fn stat_distinguishes_absent_from_not_a_file() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "d/x", b"1");
        let mut s = store(dir.path());
        assert_eq!(s.stat("nope").unwrap(), None);
        assert_eq!(s.stat("d/nope").unwrap(), None);
        assert_eq!(s.stat("nope/deeper").unwrap(), None);
        assert_eq!(s.stat("d"), Err(StoreError::Ambiguous));
        assert!(s.stat("d/x").unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_kept_as_ambiguous_with_a_warning_never_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "real.txt", b"1");
        std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("link.txt"))
            .unwrap();
        std::os::unix::fs::symlink("/definitely/not/there", dir.path().join("dangling")).unwrap();
        let mut s = store(dir.path());
        let l = s.list().unwrap();
        assert!(l.entries().contains_key("real.txt"));
        assert!(l.ambiguous().contains("link.txt"));
        assert!(l.ambiguous().contains("dangling"));
        assert_eq!(s.scan_warnings().len(), 2);
        assert_eq!(s.stat("link.txt"), Err(StoreError::Ambiguous));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_loop_through_directories_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "a/f.txt", b"1");
        std::os::unix::fs::symlink(dir.path(), dir.path().join("a/loop")).unwrap();
        let mut s = store(dir.path());
        let l = s.list().unwrap();
        assert_eq!(l.entries().len(), 1);
        assert!(l.ambiguous().contains("a/loop"));
    }

    // ---- 快取 ----

    #[test]
    fn unchanged_old_files_are_not_rehashed_but_edits_and_racy_files_are() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "old.txt", b"1");
        put(dir.path(), "edit.txt", b"1");
        put(dir.path(), "fresh.txt", b"1");
        set_mtime(dir.path(), "old.txt", 1_000);
        set_mtime(dir.path(), "edit.txt", 1_000);
        // fresh.txt 的修改時間就是「現在」：算雜湊的時間離修改時間不到 racy 門檻，不被信任。
        let mut s = store(dir.path());
        s.list().unwrap();
        assert_eq!(
            s.stats(),
            ScanStats {
                hashed: 3,
                cached: 0
            }
        );
        s.list().unwrap();
        assert_eq!(
            s.stats(),
            ScanStats {
                hashed: 1,
                cached: 2
            },
            "只有 racy 的那個重算"
        );
        // 同大小、不同內容，把修改時間設回去：奈秒不同（這裡設成別的秒）就會被發現。
        put(dir.path(), "edit.txt", b"2");
        set_mtime(dir.path(), "edit.txt", 2_000);
        let l = s.list().unwrap();
        assert_eq!(s.stats().hashed, 2);
        let before = Fingerprint::of_bytes(b"1", 1_000, &[HashKind::Md5]);
        assert_ne!(
            l.entries()["edit.txt"].hashes[0].digest,
            before.hashes[0].digest
        );
    }

    #[test]
    fn a_vanished_file_leaves_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "a", b"1");
        set_mtime(dir.path(), "a", 1_000);
        let mut s = store(dir.path());
        s.list().unwrap();
        assert_eq!(s.cache.len(), 1);
        fs::remove_file(dir.path().join("a")).unwrap();
        s.list().unwrap();
        assert!(s.cache.is_empty());
    }

    // ---- 暫存、驗證、放到正式路徑 ----

    #[test]
    fn stage_verify_commit_puts_exactly_the_streamed_bytes_at_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = store(dir.path());
        let data = vec![9u8; 700_000];
        let fp = s
            .stage_stream(&id(1), &mut Cursor::new(data.clone()), 1_234_567)
            .unwrap();
        assert_eq!(fp.size, 700_000);
        assert_eq!(fp.mtime, 1_234_567);
        // 暫存檔不在列表裡，但 stat_staged 看得到，而且和串流時算的一樣。
        assert!(s.list().unwrap().entries().is_empty());
        assert_eq!(s.stat_staged(&id(1)).unwrap(), Some(fp.clone()));
        s.commit(&id(1), "new/dir/f.bin").unwrap();
        assert_eq!(
            s.stat_staged(&id(1)).unwrap(),
            None,
            "放上去之後暫存名不見了"
        );
        assert_eq!(fs::read(dir.path().join("new/dir/f.bin")).unwrap(), data);
        assert_eq!(
            s.stat("new/dir/f.bin").unwrap(),
            Some(fp),
            "放上去的指紋和暫存時的一樣"
        );
    }

    #[test]
    fn commit_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "x.txt", b"the user's file");
        let mut s = store(dir.path());
        s.stage(&id(2), b"ours", 10).unwrap();
        assert_eq!(s.commit(&id(2), "x.txt"), Err(StoreError::AlreadyExists));
        assert_eq!(
            fs::read(dir.path().join("x.txt")).unwrap(),
            b"the user's file"
        );
        assert!(
            s.stat_staged(&id(2)).unwrap().is_some(),
            "暫存檔留著由呼叫端收拾"
        );
        s.discard_staged(&id(2)).unwrap();
        s.discard_staged(&id(2)).unwrap(); // 重複丟掉＝已完成
        assert_eq!(s.stat_staged(&id(2)).unwrap(), None);
    }

    #[test]
    fn commit_onto_a_directory_or_through_a_file_fails_without_touching_anything() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "d/inner", b"1");
        put(dir.path(), "f", b"1");
        let mut s = store(dir.path());
        s.stage(&id(3), b"x", 1).unwrap();
        assert_eq!(s.commit(&id(3), "d"), Err(StoreError::AlreadyExists));
        assert!(matches!(s.commit(&id(3), "f/sub"), Err(StoreError::Io(_))));
        assert_eq!(fs::read(dir.path().join("f")).unwrap(), b"1");
        assert!(s.stat_staged(&id(3)).unwrap().is_some());
    }

    #[test]
    fn committing_a_missing_staging_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = store(dir.path());
        assert!(matches!(s.commit(&id(9), "a"), Err(StoreError::Io(_))));
        assert_eq!(s.stat("a").unwrap(), None);
    }

    #[test]
    fn restaging_the_same_id_overwrites_the_leftover() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = store(dir.path());
        s.stage(&id(4), b"a much longer first attempt", 1).unwrap();
        s.stage(&id(4), b"short", 2).unwrap();
        let fp = s.stat_staged(&id(4)).unwrap().unwrap();
        assert_eq!((fp.size, fp.mtime), (5, 2));
    }

    #[test]
    fn a_source_that_fails_midway_leaves_a_staging_file_that_never_verifies() {
        struct Flaky(usize);
        impl Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("network gone"));
                }
                let n = buf.len().min(self.0).min(1000);
                buf[..n].fill(7);
                self.0 -= n;
                Ok(n)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut s = store(dir.path());
        let r = s.stage_stream(&id(5), &mut Flaky(5_000), 1);
        assert!(matches!(r, Err(StoreError::Io(_))));
        // 正式路徑上沒有任何東西；暫存檔是殘缺的，大小對不上 5,000 就不會被放上去。
        assert!(s.list().unwrap().entries().is_empty());
        let torn = s.stat_staged(&id(5)).unwrap();
        assert!(torn.is_none() || torn.unwrap().size <= 5_000);
    }

    #[test]
    fn staged_fingerprints_compare_equal_to_listed_ones_for_the_same_bytes() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "src.bin", b"same bytes");
        set_mtime(dir.path(), "src.bin", 5_000);
        let mut s = store(dir.path());
        let src = s.stat("src.bin").unwrap().unwrap();
        let staged = s
            .stage_stream(&id(6), &mut Cursor::new(b"same bytes".to_vec()), src.mtime)
            .unwrap();
        assert_eq!(src.compare(&staged), Match::Same);
        assert_eq!(src, staged);
    }

    // ---- 回收 ----

    #[test]
    fn recycle_moves_the_expected_version_into_the_recycle_area_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "a/b.txt", b"precious");
        let mut s = store(dir.path());
        s.set_recycle_stamp("20260101-000000");
        let fp = s.stat("a/b.txt").unwrap().unwrap();
        s.recycle("a/b.txt", Some(&fp)).unwrap();
        assert_eq!(s.stat("a/b.txt").unwrap(), None);
        let kept = dir.path().join(".mc-recycle/20260101-000000/a/b.txt");
        assert_eq!(fs::read(kept).unwrap(), b"precious");
        assert!(s.list().unwrap().entries().is_empty(), "回收區不出現在列表");
        // 重試是安全的：已經不在＝已完成。
        s.recycle("a/b.txt", Some(&fp)).unwrap();
    }

    #[test]
    fn recycle_refuses_a_version_it_has_not_seen_and_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "x.txt", b"v1");
        let mut s = store(dir.path());
        let seen = s.stat("x.txt").unwrap().unwrap();
        put(dir.path(), "x.txt", b"v2-edited-by-the-user");
        assert_eq!(
            s.recycle("x.txt", Some(&seen)),
            Err(StoreError::ChangedSinceVerified)
        );
        assert_eq!(
            fs::read(dir.path().join("x.txt")).unwrap(),
            b"v2-edited-by-the-user"
        );
        assert!(!dir.path().join(".mc-recycle").exists());
    }

    #[test]
    fn recycle_expecting_nothing_refuses_when_something_is_there() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "x.txt", b"new file the user just made");
        let mut s = store(dir.path());
        assert_eq!(
            s.recycle("x.txt", None),
            Err(StoreError::ChangedSinceVerified)
        );
        assert!(dir.path().join("x.txt").exists());
        // 預期沒有、真的沒有 → 已完成。
        s.recycle("y.txt", None).unwrap();
    }

    #[test]
    fn recycle_of_a_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "d/x", b"1");
        let mut s = store(dir.path());
        let fp = Fingerprint::new(1, 1);
        assert_eq!(s.recycle("d", Some(&fp)), Err(StoreError::Ambiguous));
        assert!(dir.path().join("d/x").exists());
    }

    #[test]
    fn recycling_the_same_path_twice_in_a_run_keeps_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = store(dir.path());
        s.set_recycle_stamp("S");
        for (i, content) in [
            b"first".as_slice(),
            b"second".as_slice(),
            b"third".as_slice(),
        ]
        .iter()
        .enumerate()
        {
            put(dir.path(), "f.txt", content);
            set_mtime(dir.path(), "f.txt", 1_000 + i as i64 * 10);
            let fp = s.stat("f.txt").unwrap().unwrap();
            s.recycle("f.txt", Some(&fp)).unwrap();
        }
        let mut found: Vec<Vec<u8>> = fs::read_dir(dir.path().join(".mc-recycle/S"))
            .unwrap()
            .map(|e| fs::read(e.unwrap().path()).unwrap())
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![b"first".to_vec(), b"second".to_vec(), b"third".to_vec()]
        );
    }

    #[test]
    fn a_change_between_the_check_and_the_move_is_caught_and_the_new_version_goes_back() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "x.txt", b"original");
        set_mtime(dir.path(), "x.txt", 1_000);
        let mut s = store(dir.path());
        let seen = s.stat("x.txt").unwrap().unwrap();
        let root = dir.path().to_path_buf();
        let r = s.recycle_inner("x.txt", Some(&seen), &mut || {
            // 使用者正好在這個空檔改了檔案（內容長度不同）。
            fs::write(root.join("x.txt"), b"edited in the gap!!").unwrap();
        });
        assert_eq!(r, Err(StoreError::ChangedSinceVerified));
        assert_eq!(
            fs::read(dir.path().join("x.txt")).unwrap(),
            b"edited in the gap!!"
        );
        assert!(
            find_files(&dir.path().join(".mc-recycle")).is_empty(),
            "改回去之後回收區裡不該留一份重複的"
        );
    }

    #[test]
    fn a_same_length_edit_in_the_gap_is_caught_by_the_full_precision_mtime() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "x.txt", b"original");
        set_mtime(dir.path(), "x.txt", 1_000);
        let mut s = store(dir.path());
        let seen = s.stat("x.txt").unwrap().unwrap();
        let root = dir.path().to_path_buf();
        let r = s.recycle_inner("x.txt", Some(&seen), &mut || {
            // 同樣長度、同一秒（秒數相同、奈秒不同）。
            let f = OpenOptions::new()
                .write(true)
                .open(root.join("x.txt"))
                .unwrap();
            (&f).write_all(b"ORIGINAL").unwrap();
            f.set_modified(UNIX_EPOCH + Duration::new(1_000, 500))
                .unwrap();
        });
        assert_eq!(r, Err(StoreError::ChangedSinceVerified));
        assert_eq!(fs::read(dir.path().join("x.txt")).unwrap(), b"ORIGINAL");
    }

    #[test]
    fn if_the_user_recreated_the_path_in_the_gap_nothing_is_overwritten_and_nothing_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "x.txt", b"original");
        set_mtime(dir.path(), "x.txt", 1_000);
        let mut s = store(dir.path());
        s.set_recycle_stamp("S");
        let seen = s.stat("x.txt").unwrap().unwrap();
        let root = dir.path().to_path_buf();
        let r = s.recycle_inner("x.txt", Some(&seen), &mut || {
            // 使用者把檔案換掉（刪了再建，內容不同）。
            fs::remove_file(root.join("x.txt")).unwrap();
            fs::write(root.join("x.txt"), b"a completely different file").unwrap();
        });
        // 被搬走的是換掉之後的新檔：複驗不符，放回原位。
        assert_eq!(r, Err(StoreError::ChangedSinceVerified));
        assert_eq!(
            fs::read(dir.path().join("x.txt")).unwrap(),
            b"a completely different file"
        );
    }

    fn find_files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    out.push(e.path());
                }
            }
        }
        out
    }

    #[test]
    fn a_deep_tree_is_listed_completely() {
        let dir = tempfile::tempdir().unwrap();
        let mut rel = String::new();
        for i in 0..40 {
            rel.push_str(&format!("d{i}/"));
        }
        rel.push_str("leaf.txt");
        put(dir.path(), &rel, b"x");
        put(dir.path(), "top.txt", b"y");
        let mut s = store(dir.path());
        let l = s.list().unwrap();
        assert_eq!(l.entries().len(), 2);
        assert!(l.entries().contains_key(&rel));
    }

    #[test]
    fn non_ascii_and_space_names_work() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "資料夾/檔案 一.txt", "內容".as_bytes());
        let mut s = store(dir.path());
        let l = s.list().unwrap();
        assert!(l.entries().contains_key("資料夾/檔案 一.txt"));
        let fp = s.stat("資料夾/檔案 一.txt").unwrap().unwrap();
        s.recycle("資料夾/檔案 一.txt", Some(&fp)).unwrap();
        assert_eq!(s.stat("資料夾/檔案 一.txt").unwrap(), None);
    }
}
