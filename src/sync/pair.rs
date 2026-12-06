//! 單組「本機↔雲」同步的決策入口（§2.8 樞紐）。
//!
//! `decide()` 是純三方比較。它看到「本機沒有、雲端沒變」就判 `RecycleRemote`——
//! 對一般同步是對的（你刪了本機 → 雲端跟著進回收），對樞紐卻是災難：樞紐把本機那份
//! 移出後正是這個狀態，照 `decide()` 走會把雲端那份也回收掉。
//!
//! 所以樞紐管理的組**必須**經過這裡：先問樞紐狀態，再決定怎麼解讀，並回報
//! 動作成功後樞紐要記什麼（[`HubEffect`]）。呼叫端不該對樞紐路徑直接呼叫 `decide()`。
//!
//! 樞紐的解讀（本機沒有這個檔時）：
//!
//! | 樞紐狀態 | 雲端沒變 | 雲端不見了 | 雲端改了 |
//! |---|---|---|---|
//! | 在本機／沒登記 | 你刪的 → 雲端進回收，記「已刪除」 | 清基準，記「已刪除」 | 改的贏，下載回來 |
//! | 移出中 | 這一輪不動（等復原） | 同左 | 同左 |
//! | 已移出 | **不動作**（不是刪除） | 有人在雲端刪了它 → 清基準，記「已刪除」 | 下載回樞紐，重新計時 |
//! | 已刪除 | 另一朵雲已刪 → 雲端進回收 | 清基準 | 改的贏，下載回來 |
//!
//! 本機有檔時：雲端刪了且本機沒變 → 本機進回收並記「已刪除」，讓另一組把它那朵雲的副本也進回收。

use crate::model::{Baseline, Fingerprint};
use crate::sync::decision::{decide, Action};
use crate::sync::hub::{HubState, HubView};

/// 這組同步是不是樞紐管理（雲↔本機↔雲 的其中一腳）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairKind {
    /// 一般本機↔雲：本機是你的工作檔，不會被移出。
    Plain,
    /// 樞紐腳：本機是中繼，驗證後會被移出。
    Hub,
}

/// 動作**成功之後**樞紐要記的事。失敗就不記；崩潰在中間，下一輪會從現況重新推出同樣的效果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubEffect {
    None,
    /// 這個路徑的內容動過了（寫入或由它上傳）→ 記「在本機」，驗證作廢、保留期重算。
    Touch,
    /// 記「已刪除」，讓另一組把它那朵雲的副本進回收。
    MarkDeleted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairDecision {
    pub action: Action,
    pub effect: HubEffect,
}

fn plain(action: Action) -> PairDecision {
    PairDecision {
        action,
        effect: HubEffect::None,
    }
}

pub fn decide_pair(
    kind: PairKind,
    hub: &dyn HubView,
    path: &str,
    baseline: Option<&Baseline>,
    local: Option<&Fingerprint>,
    remote: Option<&Fingerprint>,
) -> PairDecision {
    let action = decide(baseline, local, remote);
    if kind == PairKind::Plain {
        return plain(action);
    }

    let recorded = hub.state(path);

    // 移出中：本機那份可能已被移走，也可能還在。這一輪誰都不動它，等復原收尾。
    if recorded == Some(HubState::MovingOut) {
        return plain(Action::None);
    }

    // 本機有檔就一定是「在本機」；本機沒檔、沒登記，當作使用者刪的（見表）。
    let state = if local.is_some() {
        HubState::OnLocal
    } else {
        recorded.unwrap_or(HubState::OnLocal)
    };
    // 紀錄與實況不符（本機有檔但紀錄是已移出／已刪除／沒登記）→ 順手校正成「在本機」。
    let needs_fix = local.is_some() && recorded != Some(HubState::OnLocal);

    let effect = match &action {
        // 內容動了：下載寫進樞紐，或由樞紐上傳。
        Action::UploadLocalKeepRemoteOld
        | Action::DownloadRemoteRecycleLocalOld
        | Action::ReuploadLocalOverDelete
        | Action::RedownloadRemoteOverDelete
        | Action::UploadNew
        | Action::DownloadNew => HubEffect::Touch,

        // 雲端刪了、本機那份進回收 → 通知另一組。
        Action::RecycleLocal => HubEffect::MarkDeleted,

        // 本機沒有、雲端沒變。
        Action::RecycleRemote => match state {
            // 不是你刪的，是移出。雲端那份要留著。
            HubState::MovedOut => return plain(Action::None),
            // 另一朵雲已刪，這是傳遞，狀態已記過。
            HubState::Deleted => HubEffect::None,
            _ => HubEffect::MarkDeleted,
        },

        // 本機沒有、雲端也沒有。
        Action::DropBaseline => match state {
            HubState::Deleted => HubEffect::None,
            // 已移出之後雲端這份也不見了＝有人在雲端刪了它。
            _ => HubEffect::MarkDeleted,
        },

        Action::None | Action::UpdateBaselineOnly | Action::PairSetBaseline => {
            if needs_fix {
                HubEffect::Touch
            } else {
                HubEffect::None
            }
        }
        Action::Problem(_) => HubEffect::None,
    };

    PairDecision { action, effect }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HashKind::Md5;
    use crate::sync::decision::Problem;
    use crate::sync::hub::{Hub, HubEntry, Journal, MemJournal};

    fn fp(content: &[u8]) -> Fingerprint {
        Fingerprint::of_bytes(content, 1, &[Md5])
    }
    fn base(content: &[u8]) -> Baseline {
        Baseline {
            local: fp(content),
            remote: fp(content),
        }
    }
    fn hub_in(state: Option<HubState>) -> Hub<MemJournal> {
        let mut j = MemJournal::new();
        if let Some(s) = state {
            j.put(
                "p",
                HubEntry {
                    state: s,
                    verified: None,
                    expect: None,
                },
            )
            .unwrap();
        }
        Hub::new(j)
    }
    fn d(
        kind: PairKind,
        state: Option<HubState>,
        l: Option<&Fingerprint>,
        r: Option<&Fingerprint>,
    ) -> (Action, HubEffect) {
        let h = hub_in(state);
        let b = base(b"v1");
        let x = decide_pair(kind, &h, "p", Some(&b), l, r);
        (x.action, x.effect)
    }

    use Action as A;
    use HubEffect as E;
    use HubState as S;

    #[test]
    fn plain_pair_behaves_like_decide_and_never_touches_hub() {
        let v1 = fp(b"v1");
        assert_eq!(
            d(PairKind::Plain, None, None, Some(&v1)),
            (A::RecycleRemote, E::None)
        );
        assert_eq!(
            d(PairKind::Plain, Some(S::MovedOut), None, Some(&v1)),
            (A::RecycleRemote, E::None)
        );
        assert_eq!(
            d(PairKind::Plain, None, Some(&fp(b"v2")), Some(&v1)),
            (A::UploadLocalKeepRemoteOld, E::None)
        );
    }

    #[test]
    fn bare_decide_would_recycle_a_moved_out_file_this_is_what_pair_prevents() {
        let b = base(b"v1");
        assert_eq!(decide(Some(&b), None, Some(&b.remote)), A::RecycleRemote);
        let h = hub_in(Some(S::MovedOut));
        let x = decide_pair(PairKind::Hub, &h, "p", Some(&b), None, Some(&b.remote));
        assert_eq!(x.action, A::None);
    }

    #[test]
    fn hub_on_local_user_deleted_hub_copy() {
        let v1 = fp(b"v1");
        for st in [Some(S::OnLocal), None] {
            assert_eq!(
                d(PairKind::Hub, st, None, Some(&v1)),
                (A::RecycleRemote, E::MarkDeleted)
            );
            assert_eq!(
                d(PairKind::Hub, st, None, None),
                (A::DropBaseline, E::MarkDeleted)
            );
            assert_eq!(
                d(PairKind::Hub, st, None, Some(&fp(b"v2"))),
                (A::RedownloadRemoteOverDelete, E::Touch)
            );
        }
    }

    #[test]
    fn hub_cloud_deleted_while_hub_copy_still_there() {
        let v1 = fp(b"v1");
        assert_eq!(
            d(PairKind::Hub, Some(S::OnLocal), Some(&v1), None),
            (A::RecycleLocal, E::MarkDeleted)
        );
        // 本機改過 → 改的贏，補回雲端。
        assert_eq!(
            d(PairKind::Hub, Some(S::OnLocal), Some(&fp(b"v2")), None),
            (A::ReuploadLocalOverDelete, E::Touch)
        );
    }

    #[test]
    fn hub_moved_out_means_do_nothing_when_cloud_unchanged() {
        let v1 = fp(b"v1");
        assert_eq!(
            d(PairKind::Hub, Some(S::MovedOut), None, Some(&v1)),
            (A::None, E::None)
        );
    }

    #[test]
    fn hub_moved_out_then_cloud_deleted_marks_deleted_so_other_pair_follows() {
        assert_eq!(
            d(PairKind::Hub, Some(S::MovedOut), None, None),
            (A::DropBaseline, E::MarkDeleted)
        );
    }

    #[test]
    fn hub_moved_out_then_cloud_changed_redownloads_and_restarts_timer() {
        assert_eq!(
            d(PairKind::Hub, Some(S::MovedOut), None, Some(&fp(b"v2"))),
            (A::RedownloadRemoteOverDelete, E::Touch)
        );
    }

    #[test]
    fn hub_moving_out_is_left_alone_whatever_the_observation() {
        let v1 = fp(b"v1");
        for (l, r) in [
            (None, Some(&v1)),
            (None, None),
            (Some(&v1), Some(&v1)),
            (Some(&v1), None),
        ] {
            assert_eq!(
                d(PairKind::Hub, Some(S::MovingOut), l, r),
                (A::None, E::None)
            );
        }
        assert_eq!(
            d(PairKind::Hub, Some(S::MovingOut), None, Some(&fp(b"v2"))),
            (A::None, E::None)
        );
    }

    #[test]
    fn hub_deleted_propagates_to_this_cloud_once() {
        let v1 = fp(b"v1");
        assert_eq!(
            d(PairKind::Hub, Some(S::Deleted), None, Some(&v1)),
            (A::RecycleRemote, E::None)
        );
        assert_eq!(
            d(PairKind::Hub, Some(S::Deleted), None, None),
            (A::DropBaseline, E::None)
        );
        // 另一朵雲刪了，這朵雲卻有人改過 → 改的贏，復活。
        assert_eq!(
            d(PairKind::Hub, Some(S::Deleted), None, Some(&fp(b"v2"))),
            (A::RedownloadRemoteOverDelete, E::Touch)
        );
    }

    #[test]
    fn hub_stale_record_is_corrected_when_local_file_is_back() {
        let v1 = fp(b"v1");
        for st in [Some(S::MovedOut), Some(S::Deleted), None] {
            assert_eq!(
                d(PairKind::Hub, st, Some(&v1), Some(&v1)),
                (A::None, E::Touch),
                "{st:?}"
            );
        }
        assert_eq!(
            d(PairKind::Hub, Some(S::OnLocal), Some(&v1), Some(&v1)),
            (A::None, E::None)
        );
    }

    #[test]
    fn hub_new_files_register_as_on_local() {
        let h = hub_in(None);
        let x = decide_pair(PairKind::Hub, &h, "p", None, Some(&fp(b"n")), None);
        assert_eq!((x.action, x.effect), (A::UploadNew, E::Touch));
        let x = decide_pair(PairKind::Hub, &h, "p", None, None, Some(&fp(b"n")));
        assert_eq!((x.action, x.effect), (A::DownloadNew, E::Touch));
    }

    #[test]
    fn hub_problems_carry_no_effect() {
        let h = hub_in(Some(S::OnLocal));
        let b = base(b"v1");
        let x = decide_pair(
            PairKind::Hub,
            &h,
            "p",
            Some(&b),
            Some(&fp(b"a2")),
            Some(&fp(b"b2")),
        );
        assert_eq!(x.action, A::Problem(Problem::BothChangedDiffer));
        assert_eq!(x.effect, E::None);
    }
}
