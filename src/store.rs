//! 後端的契約（§4.2）。
//!
//! 這裡只放「契約」：同步引擎對任何後端（本機資料夾、某朵雲）的要求。
//! 這是同步版示意；正式版會是 async，但每一條契約不變。
//! 實作留在測試用的假後端（`tests/common`）——產品用的後端要等你點頭才寫。
//!
//! 四條契約：
//! 1. **讀不到 ≠ 不存在。** 回 `Err` 就是「這次沒讀成功」，呼叫端不得當成「檔案不在」。
//!    同名多份（雲端允許）也算「讀不出是哪一份」：[`Store::list`] 把它記在 [`Listing::ambiguous`]，
//!    [`Store::stat`] 回 [`StoreError::Ambiguous`]——都不是「不存在」。
//! 2. **沒有刪除。** 使用者的資料只有 [`Store::recycle`]（搬進回收區，永久保留），
//!    而且是**有條件的**：只搬「規劃時看過的那一版」，現況不同就什麼都不動。
//!    規劃到動手之間（傳輸可能要好幾分鐘）使用者隨時可能又改了它；在動手前才檢查一次永遠有空檔，
//!    所以條件要交給後端在搬的那一刻一起判斷（本機：先改名搬走再複驗；雲端：版本／etag 條件）。
//! 3. **唯一的真移除是「驗證過的移出」**，而且要出示 [`MoveProof`]；證明只有樞紐模組
//!    在「兩朵雲都驗證過、日誌已寫入」之後才發得出來，而且**一張只能用一次**——
//!    證明只保證發出那一刻的事實，舊證明不能留著重試。
//! 4. **寫入是「先暫存、驗證、再放到正式路徑」兩段式。** 正式路徑上永遠不會出現
//!    沒驗證過、寫到一半或損毀的內容——否則下一輪掃描會把它當成「使用者改的檔案」傳到另一朵雲。
//!    暫存檔不出現在 [`Store::list`]，也不是任何人的資料；程式只會丟掉自己建的暫存檔
//!    （[`Store::discard_staged`]，只認 [`StagingId`]），碰不到使用者的任何檔案。

use crate::model::Fingerprint;
use crate::sync::hub::MoveProof;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// 一次**成功**列表的結果：檔案表，加上「看不出是哪一份」的路徑。
///
/// 雲端可以讓同一個資料夾裡有兩個同名的檔案（Google Drive 就是；rclone 要用 `dedupe` 才收得掉）。
/// 這種路徑的指紋不能隨便挑一份，也**不能**當成「不存在」——那會被讀成「雲端刪了」，
/// 進而把本機那份進回收。所以它們不放進檔案表，而是記在 [`Listing::ambiguous`]，
/// 規劃時整條路徑原封不動、改列問題（見 `sync::round`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    entries: BTreeMap<String, Fingerprint>,
    ambiguous: BTreeSet<String>,
}

impl Listing {
    pub fn new() -> Listing {
        Listing::default()
    }

    /// 加一筆。同一路徑出現第二次（以及之後每一次）＝同名多份：
    /// 這個路徑改記為模糊，任何一份的指紋都不留。
    pub fn push(&mut self, path: impl Into<String>, fp: Fingerprint) {
        let path = path.into();
        if self.ambiguous.contains(&path) {
            return;
        }
        if self.entries.remove(&path).is_some() {
            self.ambiguous.insert(path);
            return;
        }
        self.entries.insert(path, fp);
    }

    /// 後端另外知道這個路徑有多份（例如另一次查詢才看得出來）。
    pub fn mark_ambiguous(&mut self, path: impl Into<String>) {
        let path = path.into();
        self.entries.remove(&path);
        self.ambiguous.insert(path);
    }

    /// 指紋明確的路徑。**不含**模糊路徑。
    pub fn entries(&self) -> &BTreeMap<String, Fingerprint> {
        &self.entries
    }

    /// 同名多份、看不出是哪一份的路徑。
    pub fn ambiguous(&self) -> &BTreeSet<String> {
        &self.ambiguous
    }

    pub fn into_parts(self) -> (BTreeMap<String, Fingerprint>, BTreeSet<String>) {
        (self.entries, self.ambiguous)
    }
}

impl FromIterator<(String, Fingerprint)> for Listing {
    fn from_iter<T: IntoIterator<Item = (String, Fingerprint)>>(iter: T) -> Self {
        let mut l = Listing::new();
        for (p, f) in iter {
            l.push(p, f);
        }
        l
    }
}

/// 暫存檔的身分。由傳輸意圖日誌的流水號鑄出：崩潰重開後仍能認出「這個暫存檔是我自己建的」，
/// 並且只靠這個名字就能收拾——不必猜哪個檔案是殘骸。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StagingId(u64);

impl StagingId {
    pub fn from_serial(serial: u64) -> StagingId {
        StagingId(serial)
    }
    pub fn serial(&self) -> u64 {
        self.0
    }
}

impl fmt::Display for StagingId {
    /// 後端用這個當暫存檔名（放在目的資料夾旁邊，同一個檔案系統／同一個雲端帳號，才能瞬間改名）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, ".mc-staging-{:016x}", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// 這次沒讀成功或寫不進去（網路、權限、磁碟…）。**不是**「不存在」。
    Io(String),
    /// 動手前複查，發現檔案和看過的那一版不同（之後有人改了它）。檔案原封不動。
    ChangedSinceVerified,
    /// 要放上去的正式路徑已經有檔案（例如舊版進回收之後，使用者又在那裡建了新檔）。
    /// 那份檔案原封不動，暫存檔留著由呼叫端收拾。這不是 bug，是正常的競態。
    AlreadyExists,
    /// 違反本契約。這是呼叫端的 bug，後端應拒絕。
    ContractViolation(String),
    /// 這個路徑上有不只一份（雲端允許同名）。讀不出「是哪一份」，所以既不是 `Ok(Some)` 也不是不存在；
    /// 什麼都不動，等使用者整理。和 `Io` 一樣是「這次沒讀成功」。
    Ambiguous,
}

pub type StoreResult<T> = Result<T, StoreError>;

pub trait Store {
    /// 列出全部路徑與指紋（不含暫存檔）。回 `Err`＝這次沒列成功，**不是**「空的」。
    /// 同名多份的路徑照實放進 [`Listing::ambiguous`]，不要挑一份、也不要漏掉。
    fn list(&mut self) -> StoreResult<Listing>;

    /// 單一路徑。`Ok(None)`＝確定不存在；`Err`＝這次沒讀成功；
    /// 同名多份＝`Err(StoreError::Ambiguous)`（不挑一份）。
    fn stat(&mut self, path: &str) -> StoreResult<Option<Fingerprint>>;

    fn read(&mut self, path: &str) -> StoreResult<Vec<u8>>;

    /// 寫到暫存檔。`mtime` 是放上正式路徑後要有的修改時間（後端不保留時間的話以後端為準，
    /// 看 [`Store::stat_staged`] 回報的指紋）。同一個 `id` 再寫＝覆蓋暫存檔。
    fn stage(&mut self, id: &StagingId, bytes: &[u8], mtime: i64) -> StoreResult<()>;

    /// 暫存檔的指紋（用目的後端自己的雜湊種類算）。`Ok(None)`＝沒有這個暫存檔。
    /// 驗證就用它：驗證不過，正式路徑上根本還沒有東西。
    fn stat_staged(&mut self, id: &StagingId) -> StoreResult<Option<Fingerprint>>;

    /// 把暫存檔放到正式路徑（改名，不重傳）。路徑上已有檔案 → [`StoreError::AlreadyExists`]，
    /// 那份檔案不動、暫存檔留著。放上去之後指紋必須和 `stat_staged` 回報的一樣——
    /// 基準記的就是那一份，不再事後重看一次。
    fn commit(&mut self, id: &StagingId, path: &str) -> StoreResult<()>;

    /// 丟掉自己建的暫存檔。沒有這個暫存檔視為已完成（讓重試安全）。
    fn discard_staged(&mut self, id: &StagingId) -> StoreResult<()>;

    /// 把檔案搬進回收區，永久保留。只搬 `expect` 那一版（`None`＝預期路徑上沒有東西）：
    /// 現況和 `expect` 不完全相同 → [`StoreError::ChangedSinceVerified`]，什麼都不動。
    /// 路徑不存在視為已完成（讓重試安全；重試時若使用者已建了新檔，新檔和 `expect` 不同，同樣被擋下）。
    fn recycle(&mut self, path: &str, expect: Option<&Fingerprint>) -> StoreResult<()>;

    /// 驗證過的移出：真正移走本機來源以釋放空間。
    ///
    /// 證明**收下就用掉**（傳值，沒有 `Clone`）：證明只保證「發出的那一刻」兩朵雲與本機一致，
    /// 不能留著重試。失敗（`Io` 或 `ChangedSinceVerified`）後要再試，必須回頭走
    /// `Hub::resume_move_out` 重新驗證兩朵雲，換一張新的。
    ///
    /// 實作必須在動手前再看一次現況：指紋和 `proof.fingerprint()` 不完全相同
    /// （驗證之後有人改了檔案）就回 `ChangedSinceVerified`，檔案不動。
    /// 真實做法：先改成同碟的暫存名（瞬間完成）→ 複驗 → 才刪；不符就改回原名。
    fn release_verified(&mut self, proof: MoveProof) -> StoreResult<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(n: u64) -> Fingerprint {
        Fingerprint::new(n, 1)
    }

    #[test]
    fn listing_keeps_unique_paths_as_entries() {
        let mut l = Listing::new();
        l.push("a", fp(1));
        l.push("b", fp(2));
        assert_eq!(l.entries().len(), 2);
        assert!(l.ambiguous().is_empty());
        assert_eq!(l.entries().get("a"), Some(&fp(1)));
    }

    #[test]
    fn a_repeated_path_becomes_ambiguous_and_keeps_no_fingerprint() {
        let mut l = Listing::new();
        l.push("dup", fp(1));
        l.push("other", fp(9));
        l.push("dup", fp(2));
        assert!(l.entries().get("dup").is_none(), "不能偷偷留下其中一份");
        assert!(l.ambiguous().contains("dup"));
        assert_eq!(l.entries().len(), 1);
    }

    #[test]
    fn a_third_copy_does_not_resurrect_the_path() {
        // 第二次把它從檔案表拿掉；第三次不能因為「表裡沒有」又把它當新的放回去。
        let mut l = Listing::new();
        l.push("dup", fp(1));
        l.push("dup", fp(2));
        l.push("dup", fp(3));
        assert!(l.entries().is_empty());
        assert_eq!(l.ambiguous().len(), 1);
    }

    #[test]
    fn mark_ambiguous_removes_an_existing_entry() {
        let mut l = Listing::new();
        l.push("x", fp(1));
        l.mark_ambiguous("x");
        l.mark_ambiguous("never-listed");
        assert!(l.entries().is_empty());
        assert_eq!(l.ambiguous().len(), 2);
    }

    #[test]
    fn collecting_from_pairs_uses_the_same_rules() {
        let l: Listing = vec![
            ("a".to_string(), fp(1)),
            ("a".to_string(), fp(2)),
            ("b".to_string(), fp(3)),
        ]
        .into_iter()
        .collect();
        let (e, a) = l.into_parts();
        assert_eq!(e.keys().collect::<Vec<_>>(), vec!["b"]);
        assert_eq!(a.iter().collect::<Vec<_>>(), vec!["a"]);
    }

    #[test]
    fn staging_id_round_trips_and_names_are_distinct_and_recognizable() {
        let a = StagingId::from_serial(1);
        let b = StagingId::from_serial(2);
        assert_ne!(a, b);
        assert_ne!(a.to_string(), b.to_string());
        assert_eq!(a.serial(), 1);
        assert_eq!(a.to_string(), ".mc-staging-0000000000000001");
        assert!(a < b);
    }
}
