//! 記憶體假後端。能照指令壞掉：暫時性失敗、崩潰、寫入損毀、整個離線；
//! 也能在「第 N 次操作之前」插入使用者的動作（模擬一輪進行到一半時使用者動了檔案）。

use super::faults::Faults;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use sync_core::model::{Fingerprint, HashKind, Match};
use sync_core::names::fold;
use sync_core::store::{Listing, StagingId, Store, StoreError, StoreResult};
use sync_core::sync::hub::MoveProof;

#[derive(Clone, Debug)]
pub struct Recycled {
    pub path: String,
    pub bytes: Vec<u8>,
    pub mtime: i64,
}

/// 使用者在這一側的動作（可預約到「第 N 次操作之前」發生）。
#[derive(Clone, Debug)]
pub enum Edit {
    Write(String, Vec<u8>),
    Delete(String),
    Touch(String),
}

pub struct FakeStore {
    pub name: String,
    files: BTreeMap<String, (Vec<u8>, i64)>,
    /// 暫存檔（不在 list 裡，也不算使用者的內容）。
    staged: BTreeMap<StagingId, (Vec<u8>, i64)>,
    bin: Vec<Recycled>,
    kinds: Vec<HashKind>,
    preserves_mtime: bool,
    clock: Rc<Cell<i64>>,
    faults: Rc<Faults>,
    /// 稽核紀錄：每次成功釋放時被移走的內容。
    pub released: Vec<(String, Vec<u8>)>,
    /// 只給「測試的測試」用：假裝後端不支援條件式回收（無視 `expect`），
    /// 用來確認測試真的能抓到「回收了沒看過的那一版」。
    pub ignore_expect: bool,
    /// 整個後端暫時連不上（網路斷、磁碟拔掉）：每個操作都回 `Io`。
    pub offline: Cell<bool>,
    /// 崩潰若發生在 `stage` 寫入途中，暫存名下會留著一份寫到一半（或寫壞）的檔案——
    /// 真實磁碟斷電就是這樣。預設開啟：重開後的收拾必須認得出它是壞的，不能把它放上正式路徑。
    pub torn_stage_on_crash: bool,
    /// 預約的使用者動作：（還剩幾次操作，動作）。
    scheduled: Vec<(u32, Edit)>,
    /// 使用者動作覆蓋或刪掉的活檔案內容。「程式造成的遺失」要和「使用者自己弄掉的」分開看。
    destroyed: Vec<Vec<u8>>,
    /// 同名多份的路徑（雲端允許；Google Drive）。列表把它們標成模糊，單點操作一律回 `Ambiguous`。
    dups: BTreeSet<String>,
    /// 不分大小寫（NTFS 預設）：`commit` 遇到只差大小寫的既有檔案要拒絕，`stat`／`read`／`recycle` 照不分大小寫找。
    case_insensitive: bool,
    /// 列表延遲（秒）：`commit` 之後這麼久之內，新檔案不出現在 `list`（`stat` 看得到）。
    /// 真實例子：Google 共用雲端硬碟配合 `--fast-list` 約一小時內看不到新檔。
    list_lag_secs: i64,
    /// 連 `stat` 也看不到延遲期間內的新檔（索引整個是舊的）。預設只有 `list` 延遲，
    /// 因為真實的列表延遲常常只出在整批列表（`--fast-list`），單點查詢另有一套；
    /// 兩種都要能測：單點查詢看得到時，執行器動手前的複查本身就會擋下一部分誤判。
    stat_lag: bool,
    committed_at: BTreeMap<String, i64>,
    /// 接下來這麼多次 `list` 會「成功地」回一份空的列表（雲端 API 偶爾回殘缺的結果，卻不報錯）。
    glitch_lists: u32,
    /// 程式自己成功 commit 過的（路徑，時間）。世界在每一輪規劃前取走，餵給守門員的「剛寫過」帳本——
    /// 等於假設真實執行器在 commit 的當下就把它記進帳本（正式版要和 commit 一起落地）。
    commit_log: Vec<(String, i64)>,
}

impl FakeStore {
    pub fn new(
        name: &str,
        kinds: &[HashKind],
        preserves_mtime: bool,
        clock: Rc<Cell<i64>>,
        faults: Rc<Faults>,
    ) -> Self {
        FakeStore {
            name: name.to_string(),
            files: BTreeMap::new(),
            staged: BTreeMap::new(),
            bin: Vec::new(),
            kinds: kinds.to_vec(),
            preserves_mtime,
            clock,
            faults,
            released: Vec::new(),
            ignore_expect: false,
            offline: Cell::new(false),
            torn_stage_on_crash: true,
            scheduled: Vec::new(),
            destroyed: Vec::new(),
            dups: BTreeSet::new(),
            case_insensitive: false,
            list_lag_secs: 0,
            stat_lag: false,
            committed_at: BTreeMap::new(),
            commit_log: Vec::new(),
            glitch_lists: 0,
        }
    }

    /// 取走（並清空）自上次以來程式成功 commit 的路徑與時間。
    pub fn take_commits(&mut self) -> Vec<(String, i64)> {
        std::mem::take(&mut self.commit_log)
    }

    // ---- 世界設定（測試開頭設好）----

    /// 讓這個路徑變成「同名多份」。
    pub fn make_duplicate(&mut self, path: &str) {
        self.dups.insert(path.to_string());
    }
    pub fn clear_duplicates(&mut self) {
        self.dups.clear();
    }
    pub fn set_case_insensitive(&mut self, on: bool) {
        self.case_insensitive = on;
    }
    pub fn set_list_lag(&mut self, secs: i64) {
        self.list_lag_secs = secs;
    }
    /// 列表延遲連單點查詢（`stat`）也一起影響。
    pub fn set_stat_lag(&mut self, on: bool) {
        self.stat_lag = on;
    }
    /// 這個路徑此刻還在列表延遲裡（剛 commit，索引還沒追上）。時鐘倒退一律當作「還在延遲裡」。
    fn lagging(&self, key: &str) -> bool {
        let now = self.clock.get();
        self.list_lag_secs > 0
            && self
                .committed_at
                .get(key)
                .is_some_and(|&t| now.checked_sub(t).is_none_or(|d| d < self.list_lag_secs))
    }
    /// 接下來 `n` 次列表成功但是空的。
    pub fn glitch_next_lists(&mut self, n: u32) {
        self.glitch_lists = n;
    }

    /// 單點操作要找的是哪一個鍵（不分大小寫時照摺疊後比）。
    fn resolve(&self, path: &str) -> Option<String> {
        if self.files.contains_key(path) {
            return Some(path.to_string());
        }
        if self.case_insensitive {
            let f = fold(path);
            return self.files.keys().find(|k| fold(k) == f).cloned();
        }
        None
    }
    fn check_unambiguous(&self, path: &str) -> StoreResult<()> {
        if self.dups.contains(path) {
            Err(StoreError::Ambiguous)
        } else {
            Ok(())
        }
    }

    // ---- 使用者直接在這一側動手（不經故障注入；每次都用目前時鐘當修改時間）----

    pub fn user_write(&mut self, path: &str, bytes: &[u8]) {
        let now = self.clock.get();
        if let Some((old, _)) = self.files.insert(path.to_string(), (bytes.to_vec(), now)) {
            self.destroyed.push(old);
        }
    }
    pub fn user_delete(&mut self, path: &str) -> Option<Vec<u8>> {
        let r = self.files.remove(path).map(|(b, _)| b);
        if let Some(b) = &r {
            self.destroyed.push(b.clone());
        }
        r
    }
    pub fn user_touch(&mut self, path: &str) {
        let now = self.clock.get();
        if let Some(f) = self.files.get_mut(path) {
            f.1 = now;
        }
    }
    /// 預約：再過 `after_ops` 次操作，使用者做 `edit`（0＝下一次操作之前）。
    pub fn schedule(&mut self, after_ops: u32, edit: Edit) {
        self.scheduled.push((after_ops, edit));
    }
    /// 還沒發生的預約動作數。
    pub fn scheduled_count(&self) -> usize {
        self.scheduled.len()
    }
    pub fn clear_schedule(&mut self) {
        self.scheduled.clear();
    }
    /// 取走（並清空）使用者弄掉的內容紀錄。
    pub fn take_destroyed(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.destroyed)
    }

    // ---- 觀察（不經故障注入）----

    pub fn get(&self, path: &str) -> Option<&Vec<u8>> {
        self.files.get(path).map(|(b, _)| b)
    }
    pub fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }
    pub fn paths(&self) -> Vec<String> {
        self.files.keys().cloned().collect()
    }
    pub fn bin(&self) -> &[Recycled] {
        &self.bin
    }
    pub fn staged_count(&self) -> usize {
        self.staged.len()
    }
    /// 目前所有暫存檔的內容（看有沒有壞掉的殘骸）。
    pub fn staged_contents(&self) -> Vec<Vec<u8>> {
        self.staged.values().map(|(b, _)| b.clone()).collect()
    }
    pub fn fingerprint_now(&self, path: &str) -> Option<Fingerprint> {
        let (b, m) = self.files.get(path)?;
        Some(Fingerprint::of_bytes(b, *m, &self.kinds))
    }
    /// 活檔案＋回收區裡出現過的所有內容。
    pub fn all_contents(&self) -> BTreeSet<Vec<u8>> {
        let mut s: BTreeSet<Vec<u8>> = self.files.values().map(|(b, _)| b.clone()).collect();
        s.extend(self.bin.iter().map(|r| r.bytes.clone()));
        s
    }
    /// 回收區裡有沒有這個路徑、且內容與 `expect` 相符的東西。
    pub fn recycled_matches(&self, path: &str, expect: &Fingerprint) -> bool {
        self.bin.iter().any(|r| {
            r.path == path
                && Fingerprint::of_bytes(&r.bytes, r.mtime, &self.kinds).compare(expect)
                    == Match::Same
        })
    }

    /// 每個 Store 操作開頭：先讓到期的預約動作發生。
    fn tick(&mut self) {
        let mut due: Vec<Edit> = Vec::new();
        self.scheduled.retain_mut(|(n, e)| {
            if *n == 0 {
                due.push(e.clone());
                false
            } else {
                *n -= 1;
                true
            }
        });
        for e in due {
            match e {
                Edit::Write(p, b) => self.user_write(&p, &b),
                Edit::Delete(p) => {
                    self.user_delete(&p);
                }
                Edit::Touch(p) => self.user_touch(&p),
            }
        }
    }

    fn gate(&mut self) -> StoreResult<()> {
        self.tick();
        if self.offline.get() {
            return Err(StoreError::Io(format!("{}: 離線", self.name)));
        }
        Ok(())
    }
    fn rd(&mut self, what: &str) -> StoreResult<()> {
        self.gate()?;
        self.faults
            .read_step(&format!("{} {}", self.name, what))
            .map_err(StoreError::Io)
    }
    fn wr(&mut self, what: &str) -> StoreResult<()> {
        self.gate()?;
        self.faults
            .step(&format!("{} {}", self.name, what))
            .map_err(StoreError::Io)
    }
}

impl Store for FakeStore {
    fn list(&mut self) -> StoreResult<Listing> {
        self.rd("list")?;
        if self.glitch_lists > 0 {
            self.glitch_lists -= 1;
            return Ok(Listing::new());
        }
        let mut out = Listing::new();
        for p in self.files.keys() {
            if self.lagging(p) {
                continue; // 剛 commit 的檔案在延遲期間不出現
            }
            out.push(p.clone(), self.fingerprint_now(p).unwrap());
        }
        for d in &self.dups {
            out.mark_ambiguous(d.clone());
        }
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> StoreResult<Option<Fingerprint>> {
        self.rd("stat")?;
        self.check_unambiguous(path)?;
        Ok(self
            .resolve(path)
            .filter(|k| !(self.stat_lag && self.lagging(k)))
            .and_then(|k| self.fingerprint_now(&k)))
    }

    fn read(&mut self, path: &str) -> StoreResult<Vec<u8>> {
        self.rd("read")?;
        self.check_unambiguous(path)?;
        self.resolve(path)
            .and_then(|k| self.files.get(&k).map(|(b, _)| b.clone()))
            .ok_or_else(|| StoreError::Io(format!("{}: 讀不到 {}", self.name, path)))
    }

    fn stage(&mut self, id: &StagingId, bytes: &[u8], mtime: i64) -> StoreResult<()> {
        let crashes_before = self.faults.crashes.get();
        if let Err(e) = self.wr("stage") {
            if self.torn_stage_on_crash && self.faults.crashes.get() > crashes_before {
                // 崩潰在寫入途中：偶數號寫壞一個位元組（大小不變），奇數號只寫了一半。
                let mut torn = bytes.to_vec();
                if id.serial().is_multiple_of(2) && !torn.is_empty() {
                    torn[0] ^= 0xFF;
                } else {
                    torn.truncate(torn.len() / 2);
                }
                self.staged.insert(*id, (torn, self.clock.get()));
            }
            return Err(e);
        }
        let mut data = bytes.to_vec();
        if self.faults.roll_corrupt() && !data.is_empty() {
            data[0] ^= 0xFF; // 傳輸中損毀一個位元組（大小不變，只有雜湊看得出來）
        }
        let m = if self.preserves_mtime {
            mtime
        } else {
            self.clock.get()
        };
        self.staged.insert(*id, (data, m));
        Ok(())
    }

    fn stat_staged(&mut self, id: &StagingId) -> StoreResult<Option<Fingerprint>> {
        self.rd("stat_staged")?;
        Ok(self
            .staged
            .get(id)
            .map(|(b, m)| Fingerprint::of_bytes(b, *m, &self.kinds)))
    }

    fn commit(&mut self, id: &StagingId, path: &str) -> StoreResult<()> {
        self.wr("commit")?;
        self.check_unambiguous(path)?;
        if self.resolve(path).is_some() {
            return Err(StoreError::AlreadyExists);
        }
        match self.staged.remove(id) {
            Some(entry) => {
                self.files.insert(path.to_string(), entry);
                let now = self.clock.get();
                self.committed_at.insert(path.to_string(), now);
                self.commit_log.push((path.to_string(), now));
                Ok(())
            }
            None => Err(StoreError::Io(format!("{}: 沒有暫存檔 {id}", self.name))),
        }
    }

    fn discard_staged(&mut self, id: &StagingId) -> StoreResult<()> {
        self.wr("discard_staged")?;
        self.staged.remove(id);
        Ok(())
    }

    fn recycle(&mut self, path: &str, expect: Option<&Fingerprint>) -> StoreResult<()> {
        self.wr("recycle")?;
        self.check_unambiguous(path)?;
        let key = self.resolve(path);
        if !self.ignore_expect {
            if let Some(k) = &key {
                if self.fingerprint_now(k).as_ref() != expect {
                    return Err(StoreError::ChangedSinceVerified);
                }
            }
        }
        if let Some(k) = key {
            if let Some((bytes, mtime)) = self.files.remove(&k) {
                self.bin.push(Recycled {
                    path: k,
                    bytes,
                    mtime,
                });
            }
        }
        Ok(())
    }

    fn release_verified(&mut self, proof: MoveProof) -> StoreResult<()> {
        self.wr("release")?;
        let path = proof.path();
        self.check_unambiguous(path)?;
        match self.fingerprint_now(path) {
            None => Ok(()), // 已經不在了：視為完成（讓重試安全）
            Some(cur) if &cur == proof.fingerprint() => {
                let (bytes, _) = self.files.remove(path).unwrap();
                self.released.push((path.to_string(), bytes));
                Ok(())
            }
            Some(_) => Err(StoreError::ChangedSinceVerified),
        }
    }
}
