//! 雙向同步的雲端後端：讓 `mcm` 的同步執行器（崩潰測試過的那一套）也能在雲端資料夾上跑。
//!
//! 照 `sync_core::store` 的四條契約：
//! 1. 讀不到 ≠ 不存在：列不出來就回錯誤（整輪不動），同名多份記成「看不出是哪一份」。
//! 2. 沒有刪除：使用者的檔案只會搬進這一組雲端資料夾的 `.mc-recycle/<時間>/`，而且只搬比對時看到的那一版。
//! 3. 「移出」（釋放空間）雲端不做。
//! 4. 寫入兩段式：先上傳成這一組根目錄的 `.mc-staging-<序號>`（實際落在雲端、拿得到雲端自己的指紋），
//!    核對過，再在雲端直接改名到正式路徑（不覆蓋）。暫存檔只有它自己（名字格式固定）才會被丟掉。
//!
//! 下載（當來源）先存成本機暫存檔再讀；上傳也先寫成本機暫存檔（一邊寫一邊算雜湊）再交給 rclone。

use crate::loc::display;
use crate::rclone::Rclone;
use crate::remote::{self, Item};
use crate::settings::now_secs;
use mcm::backend::Backend;
use mcm::hashing::{fold_hex, rclone_name, MultiHasher};
use mcm::ignore::IgnoreRules;
use mcm::localfs::utc_stamp;
use serde_json::json;
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use sync_core::model::{Fingerprint, HashKind};
use sync_core::store::{Listing, StagingId, Store, StoreError, StoreResult};
use sync_core::sync::hub::MoveProof;

pub struct RcloneStore {
    rc: Arc<Rclone>,
    remote: String,
    root: String,
    kinds: Vec<HashKind>,
    rules: IgnoreRules,
    tmp: PathBuf,
    warnings: Vec<String>,
    leftovers: Vec<String>,
    recycle_stamp: String,
}

fn io(m: impl Into<String>) -> StoreError {
    StoreError::Io(m.into())
}

/// 雲端給得出、這裡也算得出的雜湊種類（照固定順序）。本機資料夾型的帳號只用 MD5（要讀內容算）。
pub fn kinds_for(caps: &remote::Caps) -> Vec<HashKind> {
    if caps.is_local {
        return vec![HashKind::Md5];
    }
    [HashKind::Md5, HashKind::Sha1, HashKind::QuickXor, HashKind::DropboxContent]
        .into_iter()
        .filter(|k| rclone_name(*k).map(|n| caps.hashes.iter().any(|h| h == n)).unwrap_or(false))
        .collect()
}

/// 讀完就刪掉的本機暫存檔。
struct TempReader {
    file: File,
    path: PathBuf,
}

impl Read for TempReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

impl Drop for TempReader {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl RcloneStore {
    pub fn new(rc: Arc<Rclone>, remote: &str, root: &str, rules: IgnoreRules, kinds: Vec<HashKind>) -> Result<RcloneStore, String> {
        MultiHasher::new(&kinds)?;
        let tmp = std::env::temp_dir().join("mcm-sync-staging");
        std::fs::create_dir_all(&tmp).map_err(|e| format!("建不了暫存資料夾：{e}"))?;
        Ok(RcloneStore {
            rc,
            remote: remote.to_string(),
            root: root.to_string(),
            kinds,
            rules,
            tmp,
            warnings: Vec::new(),
            leftovers: Vec::new(),
            recycle_stamp: utc_stamp(now_secs()),
        })
    }

    fn fs(&self) -> String {
        remote::fs_of(&self.remote)
    }

    fn full(&self, rel: &str) -> String {
        remote::join(&self.root, rel)
    }

    fn kind_names(&self) -> Vec<&'static str> {
        self.kinds.iter().filter_map(|k| rclone_name(*k)).collect()
    }

    fn fp_of(&self, it: &Item) -> Option<Fingerprint> {
        let size = it.size?;
        let mut fp = Fingerprint::new(size, it.mtime.unwrap_or(0));
        for k in &self.kinds {
            if let Some(d) = rclone_name(*k).and_then(|n| it.hashes.get(n)).and_then(|h| fold_hex(h)) {
                fp = fp.with_hash(*k, d);
            }
        }
        Some(fp)
    }

    fn stat_item(&self, rel: &str) -> StoreResult<Option<Item>> {
        let names = self.kind_names();
        let mut opt = json!({"showHash": !names.is_empty()});
        if !names.is_empty() {
            opt["hashTypes"] = json!(names);
        }
        let v = self
            .rc
            .rc("operations/stat", json!({"fs": self.fs(), "remote": self.full(rel), "opt": opt}))
            .map_err(|e| io(e.message))?;
        if v["item"].is_null() {
            return Ok(None);
        }
        let it = remote_item(&v["item"]).ok_or_else(|| io("rclone 回的資料看不懂"))?;
        if it.is_dir {
            return Err(io(format!("{rel}：那是資料夾")));
        }
        Ok(Some(it))
    }

    fn tmp_file(&self) -> PathBuf {
        self.tmp.join(format!("{}{}", crate::fsops::PARTIAL_PREFIX, crate::fsops::unique_suffix()))
    }

    fn staging_path(&self, id: &StagingId) -> String {
        self.full(&id.to_string())
    }

    /// 本機暫存檔上傳成雲端的暫存檔，核對雲端回報的雜湊，回傳雲端那份的指紋。
    fn upload_staged(&mut self, id: &StagingId, local: &std::path::Path, size: u64, local_hex: &[(HashKind, String)]) -> StoreResult<Fingerprint> {
        self.discard_staged(id)?;
        let dir = local.parent().map(display).unwrap_or_default();
        let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        remote::copy_file(&self.rc, &dir, &name, &self.fs(), &self.staging_path(id)).map_err(|e| io(format!("上傳失敗：{}", e.message)))?;
        let it = self
            .stat_item(&id.to_string())?
            .ok_or_else(|| io("上傳之後找不到暫存檔"))?;
        let bad = |m: String, me: &mut RcloneStore| -> StoreResult<Fingerprint> {
            let _ = me.discard_staged(id);
            Err(io(m))
        };
        if it.size != Some(size) {
            return bad(format!("上傳後大小不符（{size} → {:?}），已丟掉暫存檔", it.size), self);
        }
        for (k, h) in local_hex {
            if let Some(remote_h) = rclone_name(*k).and_then(|n| it.hashes.get(n)) {
                if remote_h != h {
                    return bad(format!("上傳後 {k:?} 雜湊不符，已丟掉暫存檔"), self);
                }
            }
        }
        self.fp_of(&it).ok_or_else(|| io("雲端沒有回報大小"))
    }
}

fn remote_item(v: &serde_json::Value) -> Option<Item> {
    // 跟 remote 模組一樣的解析（Path、Name、Size、ModTime、IsDir、Hashes）。
    let size = v["Size"].as_i64().unwrap_or(-1);
    Some(Item {
        name: v["Name"].as_str()?.to_string(),
        path: v["Path"].as_str()?.to_string(),
        size: (size >= 0).then_some(size as u64),
        mtime: v["ModTime"].as_str().and_then(remote::parse_rfc3339),
        is_dir: v["IsDir"].as_bool().unwrap_or(false),
        hashes: v["Hashes"]
            .as_object()
            .map(|o| {
                o.iter()
                    .filter_map(|(k, h)| h.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_lowercase())))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

impl Store for RcloneStore {
    fn list(&mut self) -> StoreResult<Listing> {
        self.warnings.clear();
        self.leftovers.clear();
        let names = self.kind_names();
        let items = remote::list_items_kinds(&self.rc, &self.remote, &self.root, true, Some(&names))
            .map_err(|e| io(format!("{}:{} 沒有列成功：{}", self.remote, self.root, e.message)))?;
        let prefix = if self.root.is_empty() { String::new() } else { format!("{}/", self.root) };
        let mut items = items;
        items.sort_by(|a, b| a.path.cmp(&b.path));
        let mut pruned: Vec<String> = Vec::new();
        let mut out = Listing::new();
        for it in items {
            let rel = it.path.strip_prefix(&prefix).unwrap_or(&it.path).to_string();
            if rel.is_empty() || pruned.iter().any(|d| rel.starts_with(&format!("{d}/"))) {
                continue;
            }
            if !rel.contains('/') && rel.starts_with(".mc-staging-") {
                if !it.is_dir {
                    self.leftovers.push(rel);
                }
                continue;
            }
            if self.rules.is_ignored(&rel, it.is_dir) {
                if it.is_dir {
                    pruned.push(rel);
                }
                continue;
            }
            if it.is_dir {
                continue;
            }
            match self.fp_of(&it) {
                Some(fp) => out.push(rel, fp),
                None => self.warnings.push(format!("{rel}：雲端沒有給大小（例如 Google 文件這類線上格式），沒有同步")),
            }
        }
        for p in out.ambiguous() {
            self.warnings.push(format!("{p}：雲端有好幾個同名的，沒有同步（請先整理成一個）"));
        }
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> StoreResult<Option<Fingerprint>> {
        match self.stat_item(path)? {
            None => Ok(None),
            Some(it) => self.fp_of(&it).map(Some).ok_or_else(|| io(format!("{path}：雲端沒有給大小"))),
        }
    }

    fn read(&mut self, path: &str) -> StoreResult<Vec<u8>> {
        let mut r = self.open_read(path)?;
        let mut v = Vec::new();
        r.read_to_end(&mut v).map_err(|e| io(e.to_string()))?;
        Ok(v)
    }

    fn stage(&mut self, id: &StagingId, bytes: &[u8], mtime: i64) -> StoreResult<()> {
        let mut c = std::io::Cursor::new(bytes);
        self.stage_stream(id, &mut c, mtime).map(|_| ())
    }

    fn stat_staged(&mut self, id: &StagingId) -> StoreResult<Option<Fingerprint>> {
        self.stat(&id.to_string())
    }

    fn commit(&mut self, id: &StagingId, path: &str) -> StoreResult<()> {
        match remote::move_file(&self.rc, &self.fs(), &self.staging_path(id), &self.fs(), &self.full(path)) {
            Ok(()) => Ok(()),
            Err(e) if e.code == "exists" => Err(StoreError::AlreadyExists),
            Err(e) => Err(io(e.message)),
        }
    }

    fn discard_staged(&mut self, id: &StagingId) -> StoreResult<()> {
        self.rc.delete_staging(&self.fs(), &self.staging_path(id)).map_err(|e| io(e.message))
    }

    fn recycle(&mut self, path: &str, expect: Option<&Fingerprint>) -> StoreResult<()> {
        let Some(it) = self.stat_item(path)? else {
            return Ok(());
        };
        let now = self.fp_of(&it);
        if expect.is_none() || now.as_ref() != expect {
            return Err(StoreError::ChangedSinceVerified);
        }
        let target = remote::join(&format!("{}/{}", crate::fsops::RECYCLE_DIR, self.recycle_stamp), path);
        let full_target = self.full(&target);
        let parent = remote::parent_of(&full_target).to_string();
        let name = remote::name_of(&full_target).to_string();
        let free = remote::unused_name(&self.rc, &self.remote, &parent, &name).map_err(|e| io(e.message))?;
        remote::move_file(&self.rc, &self.fs(), &self.full(path), &self.fs(), &free).map_err(|e| io(e.message))
    }

    fn release_verified(&mut self, _proof: MoveProof) -> StoreResult<()> {
        Err(StoreError::ContractViolation("雲端資料夾不做「移出」".into()))
    }
}

impl Backend for RcloneStore {
    fn hash_kinds(&self) -> &[HashKind] {
        &self.kinds
    }

    fn open_read(&mut self, path: &str) -> StoreResult<Box<dyn Read>> {
        let tmp = self.tmp_file();
        let dir = tmp.parent().map(display).unwrap_or_default();
        let name = tmp.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Err(e) = remote::copy_file(&self.rc, &self.fs(), &self.full(path), &dir, &name) {
            let _ = std::fs::remove_file(&tmp);
            return Err(io(format!("下載失敗：{}", e.message)));
        }
        let file = File::open(&tmp).map_err(|e| io(e.to_string()))?;
        Ok(Box::new(TempReader { file, path: tmp }))
    }

    fn stage_stream(&mut self, id: &StagingId, src: &mut dyn Read, mtime: i64) -> StoreResult<Fingerprint> {
        let tmp = self.tmp_file();
        let result = (|| -> StoreResult<Fingerprint> {
            let mut f = File::create(&tmp).map_err(|e| io(format!("建不了暫存檔：{e}")))?;
            let mut h = MultiHasher::new(&self.kinds).map_err(io)?;
            let mut buf = vec![0u8; 1 << 20];
            let mut size = 0u64;
            loop {
                let n = match src.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(io(format!("讀取來源失敗：{e}"))),
                };
                h.update(&buf[..n]);
                f.write_all(&buf[..n]).map_err(|e| io(format!("寫暫存檔失敗：{e}")))?;
                size += n as u64;
            }
            f.sync_all().map_err(|e| io(format!("寫暫存檔失敗：{e}")))?;
            let t = if mtime >= 0 {
                SystemTime::UNIX_EPOCH + Duration::from_secs(mtime as u64)
            } else {
                SystemTime::UNIX_EPOCH
            };
            let _ = f.set_modified(t);
            drop(f);
            let hex = h.finish_hex();
            self.upload_staged(id, &tmp, size, &hex)
        })();
        let _ = std::fs::remove_file(&tmp);
        result
    }

    fn scan_warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }

    fn staging_leftovers(&self) -> Vec<String> {
        self.leftovers.clone()
    }
}
