//! 三方比較決策表（§2.8）。
//!
//! 輸入：這一組同步、這個路徑的基準（兩側各一份）、本機現況、雲端現況，各自可能不存在。
//! 輸出：一個動作，或一個「待處理問題」。純函式，不碰 I/O。
//!
//! 安全原則：
//! - 動手覆寫或回收的那一側，必定是「相對基準沒變」的一側。改過的那一側絕不被蓋掉。
//! - 一邊刪、一邊改 → 改的贏（把改過的補回去）。
//! - 只有「兩邊都改、內容又確定不同」或「沒有基準、內容確定不同」才停下來問；
//!   判斷不了時往「當作變了」走，最壞是多傳一次相同內容（舊版先進回收），不會丟資料。
//! - 本函式把「不存在」當輸入。**呼叫端必須保證那是掃描成功後的結論**（見 `round`）。

use crate::model::{Baseline, Fingerprint, Match};
use crate::names::BadName;

/// 待處理問題的原因（對齊 §2.8「停住並問」）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// 兩邊自上次同步後都改了，內容確定不同。
    BothChangedDiffer,
    /// 沒有基準、兩邊都有、內容確定不同。
    NoBaselineDiffer,
    /// 沒有共同雜湊、大小相同、修改時間又對不上，看不出是否相同。
    HashUncertain,
    /// 同名多份，或只差大小寫、或同名的檔案與資料夾——落到 Windows 上會擠在一起，看不出誰是誰。
    /// 整組路徑都原封不動（見 `sync::round`）。
    NameCollision,
    /// 這個名字在 Windows 本機建不出來（保留名稱、禁用字元、`..`、太長…），所以不下載。
    BadLocalName(BadName),
}

/// 同步要採取的動作。**覆寫前一律先把舊版進回收**；沒有任何動作會直接刪資料。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// 什麼都不用做。
    None,
    /// 本機較新 → 雲端舊版進回收，上傳。
    UploadLocalKeepRemoteOld,
    /// 雲端較新 → 本機舊版進回收，下載。
    DownloadRemoteRecycleLocalOld,
    /// 兩邊都改但內容相同 → 只更新基準。
    UpdateBaselineOnly,
    /// 雲端刪了、本機沒變 → 本機那份進回收。
    RecycleLocal,
    /// 本機刪了、雲端沒變 → 雲端那份進回收。
    RecycleRemote,
    /// 雲端刪了、本機改了 → 改的贏：本機補回雲端。
    ReuploadLocalOverDelete,
    /// 本機刪了、雲端改了 → 改的贏：雲端補回本機。
    RedownloadRemoteOverDelete,
    /// 沒有基準、只有本機有 → 當新檔上傳。
    UploadNew,
    /// 沒有基準、只有雲端有 → 當新檔下載。
    DownloadNew,
    /// 沒有基準、兩邊都有而且相同 → 配對、建立基準。
    PairSetBaseline,
    /// 兩邊都沒了 → 清掉基準。
    DropBaseline,
    /// 卡住，交你處理（只卡這一項）。
    Problem(Problem),
}

impl Action {
    /// 這個動作會**寫**本機檔案（所以檔名必須在 Windows 上建得出來）。
    pub fn writes_local(&self) -> bool {
        matches!(
            self,
            Action::DownloadRemoteRecycleLocalOld
                | Action::RedownloadRemoteOverDelete
                | Action::DownloadNew
        )
    }
}

/// 相對基準，這一側變了沒。判斷不了就算變了（見模組說明）。
pub(crate) fn changed(base: &Fingerprint, now: &Fingerprint) -> bool {
    match base.compare(now) {
        Match::Same => false,
        Match::Different => true,
        Match::Uncertain { looks_same } => !looks_same,
    }
}

/// 兩側現況的內容關係。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rel {
    Same,
    Different,
    /// 沒有共同雜湊、大小相同、時間對不上。
    Unknown,
}

fn rel(a: &Fingerprint, b: &Fingerprint) -> Rel {
    match a.compare(b) {
        Match::Same => Rel::Same,
        Match::Different => Rel::Different,
        // 沒雜湊但大小與時間都吻合 → 當作相同（§2.8 允許退回大小＋時間）。
        Match::Uncertain { looks_same: true } => Rel::Same,
        Match::Uncertain { looks_same: false } => Rel::Unknown,
    }
}

/// 一個路徑的三方現況 → 動作。
pub fn decide(
    baseline: Option<&Baseline>,
    local: Option<&Fingerprint>,
    remote: Option<&Fingerprint>,
) -> Action {
    match (baseline, local, remote) {
        // ---- 有基準，兩邊都在 ----
        (Some(base), Some(l), Some(r)) => {
            match (changed(&base.local, l), changed(&base.remote, r)) {
                (false, false) => Action::None,
                (true, false) => Action::UploadLocalKeepRemoteOld,
                (false, true) => Action::DownloadRemoteRecycleLocalOld,
                (true, true) => match rel(l, r) {
                    Rel::Same => Action::UpdateBaselineOnly,
                    Rel::Different => Action::Problem(Problem::BothChangedDiffer),
                    Rel::Unknown => Action::Problem(Problem::HashUncertain),
                },
            }
        }
        // ---- 有基準，雲端沒了 ----
        (Some(base), Some(l), None) => {
            if changed(&base.local, l) {
                Action::ReuploadLocalOverDelete // 一邊刪一邊改，改的贏
            } else {
                Action::RecycleLocal
            }
        }
        // ---- 有基準，本機沒了 ----
        (Some(base), None, Some(r)) => {
            if changed(&base.remote, r) {
                Action::RedownloadRemoteOverDelete
            } else {
                Action::RecycleRemote
            }
        }
        (Some(_), None, None) => Action::DropBaseline,

        // ---- 沒有基準 ----
        (None, Some(l), Some(r)) => match rel(l, r) {
            Rel::Same => Action::PairSetBaseline,
            Rel::Different => Action::Problem(Problem::NoBaselineDiffer),
            Rel::Unknown => Action::Problem(Problem::HashUncertain),
        },
        (None, Some(_), None) => Action::UploadNew,
        (None, None, Some(_)) => Action::DownloadNew,
        (None, None, None) => Action::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HashKind::*;

    const K: &[crate::model::HashKind] = &[Md5];

    fn fp(content: &[u8], mtime: i64) -> Fingerprint {
        Fingerprint::of_bytes(content, mtime, K)
    }
    fn base(content: &[u8], mtime: i64) -> Baseline {
        Baseline {
            local: fp(content, mtime),
            remote: fp(content, mtime),
        }
    }

    // ---- 決策表逐列（§2.8）----

    #[test]
    fn row_both_unchanged() {
        let b = base(b"v1", 1);
        assert_eq!(
            decide(Some(&b), Some(&b.local), Some(&b.remote)),
            Action::None
        );
    }

    #[test]
    fn row_local_changed_remote_unchanged() {
        let b = base(b"v1", 1);
        assert_eq!(
            decide(Some(&b), Some(&fp(b"v2", 2)), Some(&b.remote)),
            Action::UploadLocalKeepRemoteOld
        );
    }

    #[test]
    fn row_local_unchanged_remote_changed() {
        let b = base(b"v1", 1);
        assert_eq!(
            decide(Some(&b), Some(&b.local), Some(&fp(b"v2", 2))),
            Action::DownloadRemoteRecycleLocalOld
        );
    }

    #[test]
    fn row_both_changed_same_content() {
        let b = base(b"v1", 1);
        let same = fp(b"v2", 2);
        assert_eq!(
            decide(Some(&b), Some(&same), Some(&same)),
            Action::UpdateBaselineOnly
        );
    }

    #[test]
    fn row_both_changed_different_content() {
        let b = base(b"v1", 1);
        assert_eq!(
            decide(
                Some(&b),
                Some(&fp(b"v2-local", 2)),
                Some(&fp(b"v2-remote", 2))
            ),
            Action::Problem(Problem::BothChangedDiffer)
        );
    }

    #[test]
    fn row_remote_deleted_local_unchanged() {
        let b = base(b"v1", 1);
        assert_eq!(decide(Some(&b), Some(&b.local), None), Action::RecycleLocal);
    }

    #[test]
    fn row_local_deleted_remote_unchanged() {
        let b = base(b"v1", 1);
        assert_eq!(
            decide(Some(&b), None, Some(&b.remote)),
            Action::RecycleRemote
        );
    }

    #[test]
    fn row_delete_vs_edit_edit_wins_both_directions() {
        let b = base(b"v1", 1);
        assert_eq!(
            decide(Some(&b), Some(&fp(b"v2", 2)), None),
            Action::ReuploadLocalOverDelete
        );
        assert_eq!(
            decide(Some(&b), None, Some(&fp(b"v2", 2))),
            Action::RedownloadRemoteOverDelete
        );
    }

    #[test]
    fn row_both_deleted() {
        let b = base(b"v1", 1);
        assert_eq!(decide(Some(&b), None, None), Action::DropBaseline);
    }

    #[test]
    fn rows_without_baseline() {
        let x = fp(b"v1", 1);
        assert_eq!(decide(None, Some(&x), Some(&x)), Action::PairSetBaseline);
        assert_eq!(
            decide(None, Some(&fp(b"a", 1)), Some(&fp(b"b", 1))),
            Action::Problem(Problem::NoBaselineDiffer)
        );
        assert_eq!(decide(None, Some(&x), None), Action::UploadNew);
        assert_eq!(decide(None, None, Some(&x)), Action::DownloadNew);
        assert_eq!(decide(None, None, None), Action::None);
    }

    // ---- 兩側基準各記一份：修改時間、雜湊種類不同也不會誤判 ----

    #[test]
    fn per_side_baseline_tolerates_different_mtime_and_hash_kind_between_sides() {
        // 本機用抽樣雜湊、mtime=100；雲端（MEGA 類）沒雜湊、mtime=5000（上傳時間）。
        // 雙方各自對自己的基準比，都沒變 → 不動。若共用一份基準，必有一側被誤判成變了。
        let b = Baseline {
            local: Fingerprint::of_bytes(b"v1", 100, &[Sampled]),
            remote: Fingerprint::of_bytes(b"v1", 5000, &[]),
        };
        let l_now = b.local.clone();
        let r_now = b.remote.clone();
        assert_eq!(decide(Some(&b), Some(&l_now), Some(&r_now)), Action::None);
    }

    #[test]
    fn a_delete_is_judged_against_the_surviving_sides_own_baseline() {
        // 兩側基準長得不同（本機抽樣雜湊 mtime=100；雲端沒雜湊 mtime=5000＝上傳時間）。
        // 留下來的那一側沒變，就必須是「把它進回收」；若誤拿另一側的基準去比，
        // 會誤判成「改過了」→ 檔案又被傳回去，刪除永遠傳不過去。
        let b = Baseline {
            local: Fingerprint::of_bytes(b"v1", 100, &[Sampled]),
            remote: Fingerprint::of_bytes(b"v1", 5000, &[]),
        };
        assert_eq!(decide(Some(&b), Some(&b.local), None), Action::RecycleLocal);
        assert_eq!(
            decide(Some(&b), None, Some(&b.remote)),
            Action::RecycleRemote
        );
        // 真的改過的那一側照樣贏過刪除。
        let edited_local = Fingerprint::of_bytes(b"v2", 101, &[Sampled]);
        // 雲端沒雜湊：改了而且大小不同才看得出來（同大小又近的時間是已知偵測不到的情況）。
        let edited_remote = Fingerprint::of_bytes(b"v3-longer", 5001, &[]);
        assert_eq!(
            decide(Some(&b), Some(&edited_local), None),
            Action::ReuploadLocalOverDelete
        );
        assert_eq!(
            decide(Some(&b), None, Some(&edited_remote)),
            Action::RedownloadRemoteOverDelete
        );
    }

    // ---- 雜湊缺失 ----

    #[test]
    fn remote_without_hash_same_size_same_mtime_counts_as_unchanged() {
        let b = Baseline {
            local: fp(b"v1", 1),
            remote: fp(b"v1", 1).without_hashes(),
        };
        let r_now = fp(b"v1", 1).without_hashes();
        assert_eq!(
            decide(Some(&b), Some(&fp(b"v2", 2)), Some(&r_now)),
            Action::UploadLocalKeepRemoteOld
        );
    }

    #[test]
    fn remote_without_hash_size_changed_counts_as_changed() {
        let b = Baseline {
            local: fp(b"v1", 1),
            remote: fp(b"v1", 1).without_hashes(),
        };
        let r_now = fp(b"longer", 1).without_hashes();
        assert_eq!(
            decide(Some(&b), Some(&b.local), Some(&r_now)),
            Action::DownloadRemoteRecycleLocalOld
        );
    }

    #[test]
    fn remote_without_hash_same_size_but_mtime_moved_counts_as_changed_not_problem() {
        // 判斷不了 → 當作變了。只有一邊變 → 照常下載，不去煩使用者；
        // 最壞是多下載一份相同內容，本機舊版先進回收。
        let b = Baseline {
            local: fp(b"v1", 1),
            remote: fp(b"v1", 1).without_hashes(),
        };
        let r_now = fp(b"v9", 500).without_hashes(); // 同大小、時間差很多
        assert_eq!(
            decide(Some(&b), Some(&b.local), Some(&r_now)),
            Action::DownloadRemoteRecycleLocalOld
        );
    }

    #[test]
    fn both_changed_without_hash_different_size_is_a_real_conflict() {
        let b = Baseline {
            local: fp(b"v1", 1),
            remote: fp(b"v1", 1).without_hashes(),
        };
        let r_now = fp(b"zzzz", 2).without_hashes();
        assert_eq!(
            decide(Some(&b), Some(&fp(b"v2longer", 2)), Some(&r_now)),
            Action::Problem(Problem::BothChangedDiffer)
        );
    }

    #[test]
    fn both_changed_without_hash_same_size_close_mtime_looks_same() {
        let b = Baseline {
            local: fp(b"v1", 1),
            remote: fp(b"v1", 1).without_hashes(),
        };
        let l = fp(b"v2", 50).without_hashes();
        let r = fp(b"v3", 51).without_hashes();
        assert_eq!(
            decide(Some(&b), Some(&l), Some(&r)),
            Action::UpdateBaselineOnly
        );
    }

    #[test]
    fn both_changed_without_hash_same_size_far_mtime_is_uncertain_problem() {
        let b = Baseline {
            local: fp(b"v1", 1),
            remote: fp(b"v1", 1).without_hashes(),
        };
        let l = fp(b"v2", 50).without_hashes();
        let r = fp(b"v3", 900).without_hashes();
        assert_eq!(
            decide(Some(&b), Some(&l), Some(&r)),
            Action::Problem(Problem::HashUncertain)
        );
    }

    #[test]
    fn no_baseline_without_hash_same_size_far_mtime_asks_instead_of_guessing() {
        let l = fp(b"v2", 50).without_hashes();
        let r = fp(b"v3", 900).without_hashes();
        assert_eq!(
            decide(None, Some(&l), Some(&r)),
            Action::Problem(Problem::HashUncertain)
        );
    }

    #[test]
    fn no_baseline_different_hash_kinds_only_falls_back_to_size_and_time() {
        let l = Fingerprint::of_bytes(b"same", 10, &[Sampled]);
        let r = Fingerprint::of_bytes(b"same", 11, &[Md5]);
        assert_eq!(decide(None, Some(&l), Some(&r)), Action::PairSetBaseline);
    }

    // ---- 窮舉：每一種組合都要守住的性質 ----

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum S {
        Absent,
        Unchanged,
        X,
        Y,
    }

    fn side(s: S, b: &Fingerprint) -> Option<Fingerprint> {
        match s {
            S::Absent => None,
            S::Unchanged => Some(b.clone()),
            S::X => Some(fp(b"xx", 20)),
            S::Y => Some(fp(b"yy", 30)),
        }
    }

    #[test]
    fn exhaustive_with_baseline_safety_properties() {
        let b = base(b"00", 10);
        let all = [S::Absent, S::Unchanged, S::X, S::Y];
        for &ls in &all {
            for &rs in &all {
                let l = side(ls, &b.local);
                let r = side(rs, &b.remote);
                let a = decide(Some(&b), l.as_ref(), r.as_ref());
                let ctx = format!("local={ls:?} remote={rs:?} → {a:?}");
                let edited = |s: S| matches!(s, S::X | S::Y);

                // 被覆寫或被回收的那一側，必須是「沒變」的一側。
                match a {
                    Action::UploadLocalKeepRemoteOld | Action::RecycleRemote => {
                        assert_eq!(rs, S::Unchanged, "{ctx}")
                    }
                    Action::DownloadRemoteRecycleLocalOld | Action::RecycleLocal => {
                        assert_eq!(ls, S::Unchanged, "{ctx}")
                    }
                    _ => {}
                }
                // 一邊刪、一邊改 → 改的贏。
                if ls == S::Absent && edited(rs) {
                    assert_eq!(a, Action::RedownloadRemoteOverDelete, "{ctx}");
                }
                if rs == S::Absent && edited(ls) {
                    assert_eq!(a, Action::ReuploadLocalOverDelete, "{ctx}");
                }
                // 刪除只在對面沒變時傳遞。
                if ls == S::Absent && rs == S::Unchanged {
                    assert_eq!(a, Action::RecycleRemote, "{ctx}");
                }
                if rs == S::Absent && ls == S::Unchanged {
                    assert_eq!(a, Action::RecycleLocal, "{ctx}");
                }
                // 兩邊都沒了 → 清基準；兩邊都沒變 → 不動。
                if ls == S::Absent && rs == S::Absent {
                    assert_eq!(a, Action::DropBaseline, "{ctx}");
                }
                if ls == S::Unchanged && rs == S::Unchanged {
                    assert_eq!(a, Action::None, "{ctx}");
                }
                // 只有一邊改 → 往另一邊傳。
                if edited(ls) && rs == S::Unchanged {
                    assert_eq!(a, Action::UploadLocalKeepRemoteOld, "{ctx}");
                }
                if ls == S::Unchanged && edited(rs) {
                    assert_eq!(a, Action::DownloadRemoteRecycleLocalOld, "{ctx}");
                }
                // 兩邊都改：內容相同只更新基準，不同才問。
                if edited(ls) && edited(rs) {
                    if ls == rs {
                        assert_eq!(a, Action::UpdateBaselineOnly, "{ctx}");
                    } else {
                        assert_eq!(a, Action::Problem(Problem::BothChangedDiffer), "{ctx}");
                    }
                }
                // 問題只會出現在「兩邊都改而且不同」。
                if let Action::Problem(_) = a {
                    assert!(edited(ls) && edited(rs) && ls != rs, "{ctx}");
                }
            }
        }
    }

    #[test]
    fn exhaustive_without_baseline_properties() {
        let none: [S; 3] = [S::Absent, S::X, S::Y];
        for &ls in &none {
            for &rs in &none {
                let l = side(ls, &fp(b"", 0));
                let r = side(rs, &fp(b"", 0));
                let a = decide(None, l.as_ref(), r.as_ref());
                let ctx = format!("local={ls:?} remote={rs:?} → {a:?}");
                match (ls, rs) {
                    (S::Absent, S::Absent) => assert_eq!(a, Action::None, "{ctx}"),
                    (S::Absent, _) => assert_eq!(a, Action::DownloadNew, "{ctx}"),
                    (_, S::Absent) => assert_eq!(a, Action::UploadNew, "{ctx}"),
                    (x, y) if x == y => assert_eq!(a, Action::PairSetBaseline, "{ctx}"),
                    _ => assert_eq!(a, Action::Problem(Problem::NoBaselineDiffer), "{ctx}"),
                }
                // 沒有基準時，絕不覆寫、絕不回收任何一側。
                assert!(
                    !matches!(
                        a,
                        Action::UploadLocalKeepRemoteOld
                            | Action::DownloadRemoteRecycleLocalOld
                            | Action::RecycleLocal
                            | Action::RecycleRemote
                    ),
                    "{ctx}"
                );
            }
        }
    }
}
