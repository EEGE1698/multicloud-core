//! 樞紐（雲↔本機↔雲）的狀態與「移出」協定（§2.8）。
//!
//! 雲↔本機↔雲拆成兩組「本機↔雲」，共用一個本機樞紐資料夾。本機那份只是中繼與短期備份：
//! 兩朵雲都驗證過、過了保留期，才把本機那份移出以釋放空間。
//!
//! 最大的坑：移出把本機檔案移走後，另一組同步看到「本機沒了」，若當成你刪了檔案，
//! 就會把兩朵雲上的那份也移進回收——無聲地毀掉同步。所以兩組共用這張狀態表（見 `pair`）。
//!
//! 這個模組**不做 I/O**（sans-IO）：它只持有日誌、檢查證據、發出動作許可。
//! 驅動方（執行器）負責實際去 stat／移走檔案，再把結果交回來。好處：
//! - 同步或 async 都能用同一份邏輯；
//! - 「崩潰」就是驅動方在任一步之後停下來，測試不需要在產品碼裡留崩潰開關；
//! - 「先驗證、先寫日誌，才能移走本機」由型別強制：沒有 [`MoveProof`] 就沒有
//!   [`Store::release_verified`] 可呼叫，而證明只有 [`Hub::begin_move_out`] /
//!   [`Hub::resume_move_out`] 發得出來。
//!
//! 移出三步（每步之間都可能崩潰）：
//! 1. `begin_move_out`：驗證兩朵雲 → **日誌先寫「移出中」** → 回傳證明。日誌寫失敗＝沒有證明。
//! 2. 驅動方 `local.release_verified(proof)`（證明傳值、用完即棄；後端會再複查檔案沒被改過）。
//! 3. `complete_move_out`：日誌寫「已移出」。
//!
//! 崩潰後重開，對每個「移出中」呼叫 `plan_recovery`。
//!
//! [`Store::release_verified`]: crate::store::Store::release_verified

use crate::model::{Fingerprint, Match};
use crate::sync::pair::HubEffect;
use crate::sync::retention::{elapsed, Retention};
use std::collections::BTreeMap;

/// 樞紐裡一個路徑的狀態（§2.8 表格）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubState {
    /// 在本機，保留期內。
    OnLocal,
    /// 移出進行中（日誌已寫；本機檔可能還在、也可能已移走）。崩潰復原的關鍵狀態。
    MovingOut,
    /// 已移出：兩朵雲都驗證過、本機已釋放。另一組看到本機沒有時不動作。
    MovedOut,
    /// 某朵雲刪了它。另一組看到本機沒有時，把另一朵雲那份移進回收。
    Deleted,
}

/// 「兩朵雲都與本機這份一致」的紀錄。保留期從 `at` 起算。
/// 連同當時的本機指紋一起記：本機內容之後只要變了，這筆驗證就自動失效，
/// 不依賴任何人記得去清它。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub at: i64,
    pub fp: Fingerprint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubEntry {
    pub state: HubState,
    /// `None`＝尚未驗證。
    pub verified: Option<Verified>,
    /// 移出時驗證過的內容；只在 `MovingOut`／`MovedOut` 有值，復原時用來對照。
    pub expect: Option<Fingerprint>,
}

impl HubEntry {
    fn fresh(state: HubState) -> HubEntry {
        HubEntry {
            state,
            verified: None,
            expect: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalError(pub String);

/// 持久化的那份表（正式版是 SQLite）。**寫不進去就是錯誤**（鐵律 1），不是默默略過。
pub trait Journal {
    fn get(&self, path: &str) -> Option<HubEntry>;
    fn put(&mut self, path: &str, entry: HubEntry) -> Result<(), JournalError>;
    fn paths_in(&self, state: HubState) -> Vec<String>;
}

/// 記憶體日誌：測試與乾跑用。
#[derive(Clone, Debug, Default)]
pub struct MemJournal {
    map: BTreeMap<String, HubEntry>,
}

impl MemJournal {
    pub fn new() -> Self {
        MemJournal::default()
    }
}

impl Journal for MemJournal {
    fn get(&self, path: &str) -> Option<HubEntry> {
        self.map.get(path).cloned()
    }
    fn put(&mut self, path: &str, entry: HubEntry) -> Result<(), JournalError> {
        self.map.insert(path.to_string(), entry);
        Ok(())
    }
    fn paths_in(&self, state: HubState) -> Vec<String> {
        self.map
            .iter()
            .filter(|(_, e)| e.state == state)
            .map(|(p, _)| p.clone())
            .collect()
    }
}

/// 決策層只需要「問狀態」，不需要整個樞紐。
pub trait HubView {
    fn state(&self, path: &str) -> Option<HubState>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudProblem {
    /// 那朵雲沒有這個檔。
    Missing,
    /// 內容確定不同。
    Different,
    /// 無法確認（沒有共同雜湊）。雲端給不出可靠雜湊的就不移出（§2.8）。
    Unverifiable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveRefused {
    /// 狀態不是「在本機」（或沒登記）。
    WrongState(Option<HubState>),
    LocalMissing,
    Cloud {
        which: Side,
        why: CloudProblem,
    },
    /// 「移出中」寫不進日誌。沒寫進去就不發證明。
    Journal(JournalError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubError {
    Journal(JournalError),
    /// 這個路徑正在移出，別的動作不得改它的狀態（否則會把「移出中」洗成「在本機」，
    /// 而本機檔其實已被移走）。呼叫端稍後再試。
    MoveInProgress,
    WrongState(Option<HubState>),
}

impl From<JournalError> for HubError {
    fn from(e: JournalError) -> Self {
        HubError::Journal(e)
    }
}

/// 「可以移走本機來源」的證明。只有 `begin_move_out`／`resume_move_out` 造得出來
/// （欄位私有）。內含驗證當下的本機指紋，後端釋放前要再複查一次。
///
/// **一張只能用一次**：沒有 `Clone`／`Copy`，`release_verified` 收下就用掉。證明只保證
/// 「發出的那一刻」兩朵雲與本機一致；留著它過幾分鐘甚至幾小時再用，那個保證早就過期了。
/// 失敗後要重試，就回頭走 [`Hub::resume_move_out`] 重新驗證、換一張新的。
///
/// ```compile_fail,E0382
/// use sync_core::model::{Fingerprint, HashKind};
/// use sync_core::sync::hub::{Hub, MemJournal, MoveProof};
/// use sync_core::sync::pair::HubEffect;
///
/// fn release(_p: MoveProof) {}
///
/// let mut hub = Hub::new(MemJournal::new());
/// hub.apply_effect("f", HubEffect::Touch).unwrap();
/// let fp = Fingerprint::new(1, 0).with_hash(HashKind::Md5, 1);
/// let proof = hub.begin_move_out("f", Some(&fp), Some(&fp), Some(&fp)).unwrap();
/// release(proof);
/// release(proof); // 用過的證明不能再用
/// ```
///
/// ```compile_fail,E0599
/// use sync_core::sync::hub::MoveProof;
/// fn duplicate(p: &MoveProof) -> MoveProof {
///     p.clone() // 證明不能複製
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct MoveProof {
    path: String,
    fp: Fingerprint,
}

impl MoveProof {
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn fingerprint(&self) -> &Fingerprint {
        &self.fp
    }
}

/// 復原時驅動方交來的現況。
pub struct RecoveryObs<'a> {
    pub local: Option<&'a Fingerprint>,
    pub cloud_a: Option<&'a Fingerprint>,
    pub cloud_b: Option<&'a Fingerprint>,
    /// 本機或雲端的回收區裡找得到這個路徑的內容。
    pub recycled_copy_exists: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryPlan {
    /// 這個路徑不在「移出中」。
    NothingToDo,
    /// 本機還在、兩朵雲複驗都過：接著 `resume_move_out` → 釋放 → `complete_move_out`。
    ResumeMoveOut,
    /// 本機還在、複驗沒過：`revert_move_out`，退回「在本機」。
    Revert,
    /// 本機已移走：補記「已移出」（`complete_move_out`）。
    /// `cloud_*_matches` 指那朵雲目前是否還是移出時驗證過的內容；不一致只是記錄，不阻擋——
    /// 雲端後來改了或沒了，之後由各組自己的基準比對處理（改了→下載回樞紐；沒了→當作雲端刪除，
    /// 兩朵都沒了就記「已刪除」並清掉基準）。
    ///
    /// `content_found == false`：兩朵雲、兩邊的回收區都找不到這份內容。能發生的原因只有使用者
    /// （或雲端服務）自己把兩朵雲的副本都弄掉了——本程式只會搬進回收，不會讓內容憑空消失。
    /// 狀態照樣往前走（否則這個路徑會永遠卡在「移出中」，之後同名的新檔再也同步不了），
    /// 但呼叫端**必須**告警：沒有任何東西可以救回。
    MarkMovedOut {
        cloud_a_matches: bool,
        cloud_b_matches: bool,
        content_found: bool,
    },
}

pub struct Hub<J: Journal> {
    journal: J,
}

impl<J: Journal> HubView for Hub<J> {
    fn state(&self, path: &str) -> Option<HubState> {
        self.journal.get(path).map(|e| e.state)
    }
}

fn verify_copy(
    local: &Fingerprint,
    cloud: Option<&Fingerprint>,
    which: Side,
) -> Result<(), MoveRefused> {
    let why = match cloud {
        None => CloudProblem::Missing,
        Some(c) => match local.compare(c) {
            Match::Same => return Ok(()),
            Match::Different => CloudProblem::Different,
            Match::Uncertain { .. } => CloudProblem::Unverifiable,
        },
    };
    Err(MoveRefused::Cloud { which, why })
}

/// 兩朵雲是否都與本機這份確認一致（以雜湊比對；沒有共同雜湊算「無法確認」）。
///
/// 保留期起算、移出前、崩潰復原的複驗都走這一個判斷，不各寫一份——驗證標準只能有一種。
pub fn verify_clouds(
    local: &Fingerprint,
    cloud_a: Option<&Fingerprint>,
    cloud_b: Option<&Fingerprint>,
) -> Result<(), MoveRefused> {
    verify_copy(local, cloud_a, Side::A)?;
    verify_copy(local, cloud_b, Side::B)
}

impl<J: Journal> Hub<J> {
    pub fn new(journal: J) -> Self {
        Hub { journal }
    }

    pub fn journal(&self) -> &J {
        &self.journal
    }

    /// 重開程式：丟掉記憶體裡的東西，只留日誌。
    pub fn into_journal(self) -> J {
        self.journal
    }

    pub fn entry(&self, path: &str) -> Option<HubEntry> {
        self.journal.get(path)
    }

    pub fn moving_out_paths(&self) -> Vec<String> {
        self.journal.paths_in(HubState::MovingOut)
    }

    /// 動作成功後，套用決策附帶的樞紐效果（見 `pair`）。
    ///
    /// 移出中的路徑一律拒絕：否則會把「移出中」洗成「在本機」，而本機檔可能已被移走。
    pub fn apply_effect(&mut self, path: &str, effect: HubEffect) -> Result<(), HubError> {
        let entry = match effect {
            HubEffect::None => return Ok(()),
            // 內容有變動（任一側寫入了樞紐這份或由它上傳）→ 回「在本機」，驗證作廢、保留期重算。
            HubEffect::Touch => HubEntry::fresh(HubState::OnLocal),
            HubEffect::MarkDeleted => HubEntry::fresh(HubState::Deleted),
        };
        if self.state(path) == Some(HubState::MovingOut) {
            return Err(HubError::MoveInProgress);
        }
        self.journal.put(path, entry)?;
        Ok(())
    }

    /// 兩朵雲都與本機（指紋 `local_fp`）一致了：保留期從現在起算。
    /// 同一份內容已經在算的不重算（避免一再被往後推）；內容不同了就重新起算。
    pub fn mark_verified(
        &mut self,
        path: &str,
        now: i64,
        local_fp: &Fingerprint,
    ) -> Result<(), HubError> {
        match self.journal.get(path) {
            Some(e) if e.state == HubState::OnLocal => {
                let keep = e.verified.as_ref().is_some_and(|v| &v.fp == local_fp);
                if !keep {
                    self.journal.put(
                        path,
                        HubEntry {
                            verified: Some(Verified {
                                at: now,
                                fp: local_fp.clone(),
                            }),
                            ..e
                        },
                    )?;
                }
                Ok(())
            }
            other => Err(HubError::WrongState(other.map(|e| e.state))),
        }
    }

    /// 保留期是否已滿。只是「到時間了」；真正能不能移出，`begin_move_out` 會再驗一次。
    /// 本機內容和驗證當時不同（`local_fp` 對不上）就不算滿。
    pub fn due_for_move_out(
        &self,
        path: &str,
        now: i64,
        retention: Retention,
        local_fp: &Fingerprint,
    ) -> bool {
        match self.journal.get(path) {
            Some(HubEntry {
                state: HubState::OnLocal,
                verified: Some(v),
                ..
            }) => &v.fp == local_fp && elapsed(Some(v.at), now, retention),
            _ => false,
        }
    }

    /// 步驟 1。驗證兩朵雲、**先把「移出中」寫進日誌**，才發證明。
    pub fn begin_move_out(
        &mut self,
        path: &str,
        local: Option<&Fingerprint>,
        cloud_a: Option<&Fingerprint>,
        cloud_b: Option<&Fingerprint>,
    ) -> Result<MoveProof, MoveRefused> {
        let cur = self.journal.get(path);
        let state = cur.as_ref().map(|e| e.state);
        if state != Some(HubState::OnLocal) {
            return Err(MoveRefused::WrongState(state));
        }
        let l = local.ok_or(MoveRefused::LocalMissing)?;
        verify_clouds(l, cloud_a, cloud_b)?;

        let entry = HubEntry {
            state: HubState::MovingOut,
            verified: cur.and_then(|e| e.verified),
            expect: Some(l.clone()),
        };
        self.journal
            .put(path, entry)
            .map_err(MoveRefused::Journal)?;
        Ok(MoveProof {
            path: path.to_string(),
            fp: l.clone(),
        })
    }

    /// 復原用：狀態已是「移出中」且本機還在，重新驗證後發證明（不再寫日誌）。
    pub fn resume_move_out(
        &self,
        path: &str,
        local: Option<&Fingerprint>,
        cloud_a: Option<&Fingerprint>,
        cloud_b: Option<&Fingerprint>,
    ) -> Result<MoveProof, MoveRefused> {
        let state = self.state(path);
        if state != Some(HubState::MovingOut) {
            return Err(MoveRefused::WrongState(state));
        }
        let l = local.ok_or(MoveRefused::LocalMissing)?;
        verify_clouds(l, cloud_a, cloud_b)?;
        Ok(MoveProof {
            path: path.to_string(),
            fp: l.clone(),
        })
    }

    /// 步驟 3（也是復原「本機已移走」時的收尾）：「移出中」→「已移出」。
    pub fn complete_move_out(&mut self, path: &str) -> Result<(), HubError> {
        match self.journal.get(path) {
            Some(e) if e.state == HubState::MovingOut => {
                self.journal.put(
                    path,
                    HubEntry {
                        state: HubState::MovedOut,
                        ..e
                    },
                )?;
                Ok(())
            }
            other => Err(HubError::WrongState(other.map(|e| e.state))),
        }
    }

    /// 本機還在、複驗沒過：「移出中」→「在本機」，驗證作廢。
    pub fn revert_move_out(&mut self, path: &str) -> Result<(), HubError> {
        match self.journal.get(path) {
            Some(e) if e.state == HubState::MovingOut => {
                self.journal.put(path, HubEntry::fresh(HubState::OnLocal))?;
                Ok(())
            }
            other => Err(HubError::WrongState(other.map(|e| e.state))),
        }
    }

    /// 崩潰復原：對一個「移出中」的路徑，依實際現況決定下一步。純判斷，不改任何東西。
    ///
    /// 重點：本機已移走時，**絕不當成使用者刪除**，也不去「救回」——雲端的副本若後來改了或
    /// 沒了，是各組基準比對的事（沒了＝當作雲端刪除，內容已在回收區或另一朵雲）。
    pub fn plan_recovery(&self, path: &str, obs: &RecoveryObs) -> RecoveryPlan {
        let entry = match self.journal.get(path) {
            Some(e) if e.state == HubState::MovingOut => e,
            _ => return RecoveryPlan::NothingToDo,
        };
        match obs.local {
            Some(l) => {
                if verify_clouds(l, obs.cloud_a, obs.cloud_b).is_ok() {
                    RecoveryPlan::ResumeMoveOut
                } else {
                    RecoveryPlan::Revert
                }
            }
            None => {
                let matches = |c: Option<&Fingerprint>| match (c, entry.expect.as_ref()) {
                    (Some(c), Some(e)) => e.compare(c) == Match::Same,
                    _ => false,
                };
                RecoveryPlan::MarkMovedOut {
                    cloud_a_matches: matches(obs.cloud_a),
                    cloud_b_matches: matches(obs.cloud_b),
                    content_found: obs.cloud_a.is_some()
                        || obs.cloud_b.is_some()
                        || obs.recycled_copy_exists,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HashKind::*;
    use crate::sync::retention::RetentionUnit;

    fn fp(content: &[u8]) -> Fingerprint {
        Fingerprint::of_bytes(content, 100, &[Md5, QuickXor])
    }

    /// 一個已登記為「在本機」的 hub。
    fn hub_with(path: &str) -> Hub<MemJournal> {
        let mut h = Hub::new(MemJournal::new());
        h.apply_effect(path, HubEffect::Touch).unwrap();
        h
    }

    struct Flaky {
        inner: MemJournal,
        fail_puts: u32,
    }
    impl Journal for Flaky {
        fn get(&self, path: &str) -> Option<HubEntry> {
            self.inner.get(path)
        }
        fn put(&mut self, path: &str, e: HubEntry) -> Result<(), JournalError> {
            if self.fail_puts > 0 {
                self.fail_puts -= 1;
                return Err(JournalError("disk full".into()));
            }
            self.inner.put(path, e)
        }
        fn paths_in(&self, s: HubState) -> Vec<String> {
            self.inner.paths_in(s)
        }
    }

    // ---- 移出前的驗證：每一種缺陷都要被擋下，而且日誌不能動 ----

    #[test]
    fn begin_succeeds_only_when_both_clouds_verified_and_writes_moving_out_first() {
        let mut h = hub_with("f");
        let f = fp(b"data");
        let proof = h.begin_move_out("f", Some(&f), Some(&f), Some(&f)).unwrap();
        assert_eq!(proof.path(), "f");
        assert_eq!(proof.fingerprint(), &f);
        let e = h.entry("f").unwrap();
        assert_eq!(e.state, HubState::MovingOut);
        assert_eq!(e.expect, Some(f));
    }

    #[test]
    fn begin_refuses_each_cloud_defect_separately_and_leaves_journal_untouched() {
        let f = fp(b"data");
        let other = fp(b"DATA"); // 同大小、內容不同、雜湊不同
        let unverifiable = Fingerprint::of_bytes(b"data", 100, &[]); // 沒雜湊
        let wrong_domain = Fingerprint::of_bytes(b"data", 100, &[Sampled]); // 沒有共同種類

        type Case<'a> = (
            &'a str,
            Option<&'a Fingerprint>,
            Option<&'a Fingerprint>,
            MoveRefused,
        );
        let cases: Vec<Case> = vec![
            (
                "A 缺",
                None,
                Some(&f),
                MoveRefused::Cloud {
                    which: Side::A,
                    why: CloudProblem::Missing,
                },
            ),
            (
                "B 缺",
                Some(&f),
                None,
                MoveRefused::Cloud {
                    which: Side::B,
                    why: CloudProblem::Missing,
                },
            ),
            (
                "A 不同",
                Some(&other),
                Some(&f),
                MoveRefused::Cloud {
                    which: Side::A,
                    why: CloudProblem::Different,
                },
            ),
            (
                "B 不同",
                Some(&f),
                Some(&other),
                MoveRefused::Cloud {
                    which: Side::B,
                    why: CloudProblem::Different,
                },
            ),
            (
                "A 無雜湊",
                Some(&unverifiable),
                Some(&f),
                MoveRefused::Cloud {
                    which: Side::A,
                    why: CloudProblem::Unverifiable,
                },
            ),
            (
                "B 無雜湊",
                Some(&f),
                Some(&unverifiable),
                MoveRefused::Cloud {
                    which: Side::B,
                    why: CloudProblem::Unverifiable,
                },
            ),
            (
                "A 不同域",
                Some(&wrong_domain),
                Some(&f),
                MoveRefused::Cloud {
                    which: Side::A,
                    why: CloudProblem::Unverifiable,
                },
            ),
            (
                "B 不同域",
                Some(&f),
                Some(&wrong_domain),
                MoveRefused::Cloud {
                    which: Side::B,
                    why: CloudProblem::Unverifiable,
                },
            ),
        ];
        for (name, a, b, want) in cases {
            let mut h = hub_with("f");
            let before = h.entry("f");
            assert_eq!(h.begin_move_out("f", Some(&f), a, b), Err(want), "{name}");
            assert_eq!(h.entry("f"), before, "{name}：日誌不得被動到");
        }
    }

    #[test]
    fn begin_refuses_when_local_missing_or_state_wrong() {
        let f = fp(b"data");
        let mut h = hub_with("f");
        assert_eq!(
            h.begin_move_out("f", None, Some(&f), Some(&f)),
            Err(MoveRefused::LocalMissing)
        );

        let mut h = Hub::new(MemJournal::new()); // 沒登記
        assert_eq!(
            h.begin_move_out("f", Some(&f), Some(&f), Some(&f)),
            Err(MoveRefused::WrongState(None))
        );
        for st in [HubState::MovingOut, HubState::MovedOut, HubState::Deleted] {
            let mut j = MemJournal::new();
            j.put(
                "f",
                HubEntry {
                    state: st,
                    verified: None,
                    expect: None,
                },
            )
            .unwrap();
            let mut h = Hub::new(j);
            assert_eq!(
                h.begin_move_out("f", Some(&f), Some(&f), Some(&f)),
                Err(MoveRefused::WrongState(Some(st)))
            );
        }
    }

    #[test]
    fn journal_write_failure_means_no_proof_and_state_unchanged() {
        let f = fp(b"data");
        let mut j = Flaky {
            inner: MemJournal::new(),
            fail_puts: 0,
        };
        j.inner
            .put("f", HubEntry::fresh(HubState::OnLocal))
            .unwrap();
        j.fail_puts = 1;
        let mut h = Hub::new(j);
        let r = h.begin_move_out("f", Some(&f), Some(&f), Some(&f));
        assert!(matches!(r, Err(MoveRefused::Journal(_))));
        assert_eq!(h.state("f"), Some(HubState::OnLocal));
    }

    // ---- 完成、退回、拒絕被洗掉 ----

    #[test]
    fn complete_and_revert_only_from_moving_out() {
        let f = fp(b"data");
        let mut h = hub_with("f");
        assert_eq!(
            h.complete_move_out("f"),
            Err(HubError::WrongState(Some(HubState::OnLocal)))
        );
        assert_eq!(
            h.revert_move_out("f"),
            Err(HubError::WrongState(Some(HubState::OnLocal)))
        );
        let _p = h.begin_move_out("f", Some(&f), Some(&f), Some(&f)).unwrap();
        h.complete_move_out("f").unwrap();
        assert_eq!(h.state("f"), Some(HubState::MovedOut));
        assert!(
            h.entry("f").unwrap().expect.is_some(),
            "已移出仍保留驗證過的指紋"
        );

        let mut h = hub_with("g");
        let _p = h.begin_move_out("g", Some(&f), Some(&f), Some(&f)).unwrap();
        h.revert_move_out("g").unwrap();
        let e = h.entry("g").unwrap();
        assert_eq!(
            (e.state, e.verified, e.expect),
            (HubState::OnLocal, None, None)
        );
    }

    #[test]
    fn effects_cannot_wash_out_a_moving_out_entry() {
        let f = fp(b"data");
        let mut h = hub_with("f");
        let _p = h.begin_move_out("f", Some(&f), Some(&f), Some(&f)).unwrap();
        for ef in [HubEffect::Touch, HubEffect::MarkDeleted] {
            assert_eq!(h.apply_effect("f", ef), Err(HubError::MoveInProgress));
            assert_eq!(h.state("f"), Some(HubState::MovingOut));
        }
        assert_eq!(h.apply_effect("f", HubEffect::None), Ok(()));
    }

    #[test]
    fn effects_touch_and_mark_deleted() {
        let f = fp(b"data");
        let mut h = hub_with("f");
        h.mark_verified("f", 50, &f).unwrap();
        assert_eq!(
            h.entry("f").unwrap().verified,
            Some(Verified {
                at: 50,
                fp: f.clone()
            })
        );
        h.apply_effect("f", HubEffect::Touch).unwrap(); // 內容有變 → 驗證作廢
        assert_eq!(h.entry("f").unwrap().verified, None);
        h.apply_effect("f", HubEffect::MarkDeleted).unwrap();
        assert_eq!(h.state("f"), Some(HubState::Deleted));
        h.apply_effect("f", HubEffect::Touch).unwrap(); // 編輯贏過刪除 → 復活
        assert_eq!(h.state("f"), Some(HubState::OnLocal));
    }

    #[test]
    fn mark_verified_keeps_the_earliest_time_for_the_same_content_and_requires_on_local() {
        let f = fp(b"data");
        let g = fp(b"DATA");
        let mut h = hub_with("f");
        h.mark_verified("f", 100, &f).unwrap();
        h.mark_verified("f", 999, &f).unwrap();
        assert_eq!(
            h.entry("f").unwrap().verified.unwrap().at,
            100,
            "同一份內容不可一再往後推"
        );
        h.mark_verified("f", 500, &g).unwrap();
        let v = h.entry("f").unwrap().verified.unwrap();
        assert_eq!((v.at, v.fp), (500, g), "內容換了就重新起算");
        h.apply_effect("f", HubEffect::MarkDeleted).unwrap();
        assert_eq!(
            h.mark_verified("f", 5, &f),
            Err(HubError::WrongState(Some(HubState::Deleted)))
        );
        assert_eq!(
            h.mark_verified("nope", 5, &f),
            Err(HubError::WrongState(None))
        );
    }

    #[test]
    fn due_for_move_out_follows_retention_and_state() {
        let f = fp(b"data");
        let r = Retention {
            amount: 2,
            unit: RetentionUnit::Hours,
        };
        let mut h = hub_with("f");
        assert!(
            !h.due_for_move_out("f", 10_000_000, r, &f),
            "沒驗證過永遠不到期"
        );
        h.mark_verified("f", 1000, &f).unwrap();
        assert!(!h.due_for_move_out("f", 1000 + 7199, r, &f));
        assert!(h.due_for_move_out("f", 1000 + 7200, r, &f));
        assert!(h.due_for_move_out("f", 1000, Retention::IMMEDIATE, &f));
        assert!(!h.due_for_move_out("missing", 1_000_000_000, Retention::IMMEDIATE, &f));
        h.apply_effect("f", HubEffect::Touch).unwrap(); // 內容變了 → 重新計時
        assert!(!h.due_for_move_out("f", 10_000_000, Retention::IMMEDIATE, &f));
    }

    #[test]
    fn verification_is_void_if_local_content_differs_even_without_a_touch() {
        // 即使 Touch 因故沒記到（崩潰、日誌寫失敗），內容一變，驗證就自動失效。
        let f = fp(b"data");
        let edited = fp(b"DATA");
        let mut h = hub_with("f");
        h.mark_verified("f", 0, &f).unwrap();
        assert!(h.due_for_move_out("f", 10, Retention::IMMEDIATE, &f));
        assert!(!h.due_for_move_out("f", 10, Retention::IMMEDIATE, &edited));
    }

    // ---- 復原 ----

    fn moving_out(path: &str, f: &Fingerprint) -> Hub<MemJournal> {
        let mut h = hub_with(path);
        h.begin_move_out(path, Some(f), Some(f), Some(f)).unwrap();
        h
    }

    fn obs<'a>(
        local: Option<&'a Fingerprint>,
        a: Option<&'a Fingerprint>,
        b: Option<&'a Fingerprint>,
        recycled: bool,
    ) -> RecoveryObs<'a> {
        RecoveryObs {
            local,
            cloud_a: a,
            cloud_b: b,
            recycled_copy_exists: recycled,
        }
    }

    #[test]
    fn recovery_when_not_moving_out_does_nothing() {
        let f = fp(b"data");
        let h = hub_with("f");
        assert_eq!(
            h.plan_recovery("f", &obs(Some(&f), Some(&f), Some(&f), false)),
            RecoveryPlan::NothingToDo
        );
        assert_eq!(
            h.plan_recovery("nope", &obs(None, None, None, false)),
            RecoveryPlan::NothingToDo
        );
    }

    #[test]
    fn recovery_with_local_present_resumes_only_if_both_clouds_verify() {
        let f = fp(b"data");
        let edited = fp(b"DATA");
        let h = moving_out("f", &f);
        assert_eq!(
            h.plan_recovery("f", &obs(Some(&f), Some(&f), Some(&f), false)),
            RecoveryPlan::ResumeMoveOut
        );
        assert_eq!(
            h.plan_recovery("f", &obs(Some(&f), None, Some(&f), false)),
            RecoveryPlan::Revert
        );
        assert_eq!(
            h.plan_recovery("f", &obs(Some(&f), Some(&f), None, false)),
            RecoveryPlan::Revert
        );
        assert_eq!(
            h.plan_recovery("f", &obs(Some(&f), Some(&edited), Some(&f), false)),
            RecoveryPlan::Revert
        );
        // 使用者在崩潰前改了本機檔：與兩朵雲都對不上 → 退回，不可移走。
        assert_eq!(
            h.plan_recovery("f", &obs(Some(&edited), Some(&f), Some(&f), false)),
            RecoveryPlan::Revert
        );
        let nohash = Fingerprint::of_bytes(b"data", 100, &[]);
        assert_eq!(
            h.plan_recovery("f", &obs(Some(&f), Some(&nohash), Some(&f), false)),
            RecoveryPlan::Revert
        );
    }

    #[test]
    fn recovery_with_local_gone_marks_moved_out_and_never_treats_it_as_a_user_delete() {
        let f = fp(b"data");
        let newer = fp(b"DATA");
        let h = moving_out("f", &f);
        assert_eq!(
            h.plan_recovery("f", &obs(None, Some(&f), Some(&f), false)),
            RecoveryPlan::MarkMovedOut {
                cloud_a_matches: true,
                cloud_b_matches: true,
                content_found: true
            }
        );
        // 只剩一朵雲：照樣補記已移出（另一朵由基準比對當作雲端刪除處理）。
        assert_eq!(
            h.plan_recovery("f", &obs(None, Some(&f), None, false)),
            RecoveryPlan::MarkMovedOut {
                cloud_a_matches: true,
                cloud_b_matches: false,
                content_found: true
            }
        );
        // 雲端後來改了：仍補記，並如實標示不一致。
        assert_eq!(
            h.plan_recovery("f", &obs(None, Some(&f), Some(&newer), false)),
            RecoveryPlan::MarkMovedOut {
                cloud_a_matches: true,
                cloud_b_matches: false,
                content_found: true
            }
        );
        // 兩朵雲都沒了但回收區有 → 補記。
        assert_eq!(
            h.plan_recovery("f", &obs(None, None, None, true)),
            RecoveryPlan::MarkMovedOut {
                cloud_a_matches: false,
                cloud_b_matches: false,
                content_found: true
            }
        );
    }

    #[test]
    fn recovery_with_nothing_found_anywhere_still_moves_on_but_says_so() {
        // 本機已移走、兩朵雲和回收區都找不到：不能卡在「移出中」（卡住的話，同名新檔永遠同步不了），
        // 但要明確告知「沒有任何東西可以救回」，呼叫端據此告警。
        let f = fp(b"data");
        let h = moving_out("f", &f);
        assert_eq!(
            h.plan_recovery("f", &obs(None, None, None, false)),
            RecoveryPlan::MarkMovedOut {
                cloud_a_matches: false,
                cloud_b_matches: false,
                content_found: false
            }
        );
        // 只要任何一處找得到，就不是「找不到」。
        for (a, b, rec) in [
            (Some(&f), None, false),
            (None, Some(&f), false),
            (None, None, true),
        ] {
            match h.plan_recovery("f", &obs(None, a, b, rec)) {
                RecoveryPlan::MarkMovedOut { content_found, .. } => assert!(content_found),
                other => panic!("{other:?}"),
            }
        }
        // 計畫本身不改任何東西。
        assert_eq!(h.state("f"), Some(HubState::MovingOut));
    }

    #[test]
    fn resume_requires_moving_out_and_reverifies() {
        let f = fp(b"data");
        let mut h = hub_with("f");
        assert_eq!(
            h.resume_move_out("f", Some(&f), Some(&f), Some(&f))
                .unwrap_err(),
            MoveRefused::WrongState(Some(HubState::OnLocal))
        );
        h.begin_move_out("f", Some(&f), Some(&f), Some(&f)).unwrap();
        assert!(h.resume_move_out("f", Some(&f), Some(&f), Some(&f)).is_ok());
        assert_eq!(
            h.resume_move_out("f", Some(&f), None, Some(&f))
                .unwrap_err(),
            MoveRefused::Cloud {
                which: Side::A,
                why: CloudProblem::Missing
            }
        );
        assert_eq!(
            h.resume_move_out("f", None, Some(&f), Some(&f))
                .unwrap_err(),
            MoveRefused::LocalMissing
        );
    }

    #[test]
    fn moving_out_paths_lists_only_moving_out() {
        let f = fp(b"data");
        let mut h = hub_with("a");
        h.apply_effect("b", HubEffect::Touch).unwrap();
        h.begin_move_out("a", Some(&f), Some(&f), Some(&f)).unwrap();
        assert_eq!(h.moving_out_paths(), vec!["a".to_string()]);
    }
}
