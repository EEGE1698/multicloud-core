//! 雜湊快取：路徑＋大小＋修改時間都沒變，就沿用上次算的雜湊，不重讀整個檔案。
//!
//! 這是 rsync 等工具的「快速檢查」，弱點是同樣的：內容變了、大小和修改時間卻沒變的檔案會被當成沒變。
//! 唯一常見的實際情形是「剛算完雜湊、同一個時間刻度內又被改」——檔案系統的時間戳粗到分不出先後
//! （FAT 兩秒、ext3 一秒）。對策是 git 的「racy」做法：算雜湊的時間離檔案修改時間不到
//! [`RACY_SECS`] 秒的紀錄不信，下次一定重算。
//!
//! 快取只是加速，掉了不影響正確性，只是慢；所以存檔失敗、讀檔失敗都不當成錯誤。

use crate::codec::{kind_from_name, kind_name};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use sync_core::model::{Hash, HashKind};

/// 算雜湊的時間比檔案修改時間晚不到（含）這麼多秒，就不信這筆紀錄。
pub const RACY_SECS: i64 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    size: u64,
    mtime_ns: i64,
    hashed_at: i64,
    hashes: Vec<Hash>,
}

#[derive(Clone, Debug, Default)]
pub struct HashCache {
    kinds: Vec<HashKind>,
    map: BTreeMap<String, Entry>,
    dirty: bool,
}

/// 存檔裡的一筆：（大小，修改時間奈秒，算雜湊當下的時間，各種雜湊的名字與前 8 位元組）。
type FileEntry = (u64, i64, i64, Vec<(String, u64)>);

#[derive(Serialize, Deserialize)]
struct FileForm {
    version: u32,
    kinds: Vec<String>,
    entries: BTreeMap<String, FileEntry>,
}

fn secs_of_ns(ns: i64) -> i64 {
    ns.div_euclid(1_000_000_000)
}

impl HashCache {
    pub fn new(kinds: &[HashKind]) -> HashCache {
        HashCache {
            kinds: kinds.to_vec(),
            map: BTreeMap::new(),
            dirty: false,
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// 可信的紀錄才回傳。
    pub fn lookup(&self, rel: &str, size: u64, mtime_ns: i64) -> Option<Vec<Hash>> {
        let e = self.map.get(rel)?;
        if e.size != size || e.mtime_ns != mtime_ns {
            return None;
        }
        // 算雜湊那一刻離修改時間太近＝可能在同一個時間刻度內又被改了。
        if e.hashed_at.saturating_sub(secs_of_ns(e.mtime_ns)) <= RACY_SECS {
            return None;
        }
        Some(e.hashes.clone())
    }

    pub fn insert(
        &mut self,
        rel: &str,
        size: u64,
        mtime_ns: i64,
        hashed_at: i64,
        hashes: Vec<Hash>,
    ) {
        let e = Entry {
            size,
            mtime_ns,
            hashed_at,
            hashes,
        };
        if self.map.get(rel) != Some(&e) {
            self.map.insert(rel.to_string(), e);
            self.dirty = true;
        }
    }

    /// 完整列表之後，丟掉已經不存在的路徑。
    pub fn retain_paths(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let before = self.map.len();
        self.map.retain(|p, _| keep(p));
        if self.map.len() != before {
            self.dirty = true;
        }
    }

    /// 讀不到、壞掉、種類對不上都回空快取。
    pub fn load(path: &Path, kinds: &[HashKind]) -> HashCache {
        let mut c = HashCache::new(kinds);
        let Ok(text) = fs::read_to_string(path) else {
            return c;
        };
        let Ok(form) = serde_json::from_str::<FileForm>(&text) else {
            return c;
        };
        let file_kinds: Option<Vec<HashKind>> =
            form.kinds.iter().map(|k| kind_from_name(k)).collect();
        if form.version != 1 || file_kinds.as_deref() != Some(kinds) {
            return c;
        }
        for (p, (size, mtime_ns, hashed_at, hs)) in form.entries {
            let hashes: Option<Vec<Hash>> = hs
                .into_iter()
                .map(|(k, digest)| kind_from_name(&k).map(|kind| Hash { kind, digest }))
                .collect();
            let Some(hashes) = hashes else {
                return HashCache::new(kinds);
            };
            c.map.insert(
                p,
                Entry {
                    size,
                    mtime_ns,
                    hashed_at,
                    hashes,
                },
            );
        }
        c
    }

    /// 沒有變動就不寫。先寫暫存再改名，中途斷電也不會留下半份。
    pub fn save(&mut self, path: &Path) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let form = FileForm {
            version: 1,
            kinds: self
                .kinds
                .iter()
                .map(|k| kind_name(*k).to_string())
                .collect(),
            entries: self
                .map
                .iter()
                .map(|(p, e)| {
                    (
                        p.clone(),
                        (
                            e.size,
                            e.mtime_ns,
                            e.hashed_at,
                            e.hashes
                                .iter()
                                .map(|h| (kind_name(h.kind).to_string(), h.digest))
                                .collect(),
                        ),
                    )
                })
                .collect(),
        };
        let json = serde_json::to_vec(&form).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: i64 = 1_000_000_000;

    fn h(d: u64) -> Vec<Hash> {
        vec![Hash {
            kind: HashKind::Md5,
            digest: d,
        }]
    }

    #[test]
    fn a_matching_old_entry_is_trusted() {
        let mut c = HashCache::new(&[HashKind::Md5]);
        c.insert("a", 10, 1_000 * NS, 5_000, h(1));
        assert_eq!(c.lookup("a", 10, 1_000 * NS), Some(h(1)));
    }

    #[test]
    fn a_different_size_or_mtime_misses() {
        let mut c = HashCache::new(&[HashKind::Md5]);
        c.insert("a", 10, 1_000 * NS, 5_000, h(1));
        assert_eq!(c.lookup("a", 11, 1_000 * NS), None);
        assert_eq!(c.lookup("a", 10, 1_000 * NS + 1), None, "奈秒不同也算變了");
        assert_eq!(c.lookup("b", 10, 1_000 * NS), None);
    }

    #[test]
    fn an_entry_hashed_right_after_the_modification_is_not_trusted() {
        // racy：修改時間 1000 秒，2 秒內算的雜湊不信；3 秒以後才信。
        let mut c = HashCache::new(&[HashKind::Md5]);
        for (hashed_at, trusted) in [
            (1_000, false),
            (1_001, false),
            (1_002, false),
            (1_003, true),
        ] {
            c.insert("a", 10, 1_000 * NS + 5, hashed_at, h(1));
            assert_eq!(
                c.lookup("a", 10, 1_000 * NS + 5).is_some(),
                trusted,
                "hashed_at={hashed_at}"
            );
        }
    }

    #[test]
    fn negative_mtimes_are_floored_not_truncated() {
        // -0.5 秒 → 第 -1 秒。
        assert_eq!(secs_of_ns(-NS / 2), -1);
        let mut c = HashCache::new(&[HashKind::Md5]);
        c.insert("a", 1, -NS / 2, 10, h(1));
        assert!(c.lookup("a", 1, -NS / 2).is_some());
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("hc.json");
        let mut c = HashCache::new(&[HashKind::Md5, HashKind::Sha1]);
        c.insert("a/b", 3, 7 * NS, 100, h(u64::MAX));
        c.save(&p).unwrap();
        let back = HashCache::load(&p, &[HashKind::Md5, HashKind::Sha1]);
        assert_eq!(back.lookup("a/b", 3, 7 * NS), Some(h(u64::MAX)));
        assert_eq!(back.len(), 1);
    }

    #[test]
    fn a_cache_for_other_hash_kinds_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("hc.json");
        let mut c = HashCache::new(&[HashKind::Md5]);
        c.insert("a", 3, 7 * NS, 100, h(1));
        c.save(&p).unwrap();
        assert!(HashCache::load(&p, &[HashKind::Sha1]).is_empty());
        assert!(HashCache::load(&p, &[HashKind::Md5, HashKind::Sha1]).is_empty());
    }

    #[test]
    fn a_missing_or_corrupt_file_gives_an_empty_cache() {
        let dir = tempfile::tempdir().unwrap();
        assert!(HashCache::load(&dir.path().join("nope"), &[HashKind::Md5]).is_empty());
        let p = dir.path().join("bad");
        fs::write(&p, b"{not json").unwrap();
        assert!(HashCache::load(&p, &[HashKind::Md5]).is_empty());
    }

    #[test]
    fn retain_drops_vanished_paths_and_unchanged_saves_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("hc.json");
        let mut c = HashCache::new(&[HashKind::Md5]);
        c.insert("keep", 1, NS, 100, h(1));
        c.insert("gone", 1, NS, 100, h(2));
        c.retain_paths(|x| x == "keep");
        assert_eq!(c.len(), 1);
        c.save(&p).unwrap();
        let t0 = fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        c.insert("keep", 1, NS, 100, h(1)); // 相同內容再插入：不算變動
        c.save(&p).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().modified().unwrap(), t0);
    }
}
