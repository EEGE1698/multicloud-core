//! 一輪同步的規劃：把「掃描結果」變成「動作清單」（§2.8、§4.5 鐵律 1）。
//!
//! 鐵律 1：**讀不到來源，和寫不進資料庫同級。** 這一趟沒成功掃完，就不能拿「沒看到」
//! 當「不存在」。所以規劃函式吃的是 [`ScanOutcome`]，不是裸的檔案表：
//! 任何一側掃描失敗（或只掃了一半），整輪中止、**零動作**——不是「空資料夾」。
//! 「成功掃完、結果是空的」是另一回事（你真的清空了資料夾），照常規劃。
//!
//! 同一條鐵律的延伸：**「看不出是哪一份」也不是「不存在」。** 雲端允許同名多份、Windows 本機不分大小寫，
//! 這些路徑（[`Snapshot::ambiguous`]、[`names::clashes`]）整組原封不動，只回報
//! [`Problem::NameCollision`]；若把它們從結果裡剔掉，就會被讀成「對面刪了」，連鎖把另一側的檔案進回收。
//! 要寫到本機的路徑，名字在 Windows 上建不出來（保留名稱、`..`、太長…）也一樣先停下來
//! （[`Problem::BadLocalName`]）。
//!
//! 這裡是「決策表＋碰撞／檔名檢查」的底層；跨輪的保險（大量變動保險絲、雲端消失的二次確認）在
//! [`crate::sync::guard::Guard`]，正式流程應該走那邊。
//!
//! 尚未做（照實寫）：搬移／改名偵測。目前改名＝舊名進回收＋新名上傳／下載，安全但浪費流量；
//! 只差大小寫的改名會被當成碰撞、列成待處理問題。規劃書要求靠檔案系統 ID／雲端節點 ID 認出搬移，那是掃描層的事。

use crate::model::{Baseline, Fingerprint};
use crate::names;
use crate::store::Listing;
use crate::sync::breaker::Trip;
use crate::sync::decision::{Action, Problem};
use crate::sync::hub::{HubState, HubView};
use crate::sync::pair::{decide_pair, HubEffect, PairDecision, PairKind};
use std::collections::{BTreeMap, BTreeSet};

/// 一次**成功且完整**的掃描結果。只能由 [`ScanOutcome::complete`]／[`ScanOutcome::from_listing`] 包裝出來。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    entries: BTreeMap<String, Fingerprint>,
    ambiguous: BTreeSet<String>,
}

impl Snapshot {
    /// 指紋明確的路徑；模糊路徑（同名多份）回 `None`——**不代表不存在**，要用 [`Snapshot::is_ambiguous`] 分。
    pub fn get(&self, path: &str) -> Option<&Fingerprint> {
        self.entries.get(path)
    }
    /// 看見的路徑數（明確的加上模糊的）。
    pub fn len(&self) -> usize {
        self.entries.len() + self.ambiguous.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn is_ambiguous(&self, path: &str) -> bool {
        self.ambiguous.contains(path)
    }
    pub fn ambiguous(&self) -> &BTreeSet<String> {
        &self.ambiguous
    }
    pub fn entries(&self) -> &BTreeMap<String, Fingerprint> {
        &self.entries
    }
    /// 這個路徑這次「有沒有被看見」：明確的或模糊的都算看見。
    pub fn is_seen(&self, path: &str) -> bool {
        self.entries.contains_key(path) || self.ambiguous.contains(path)
    }
}

/// 掃描的兩種結局。沒有「部分成功」這一種——只掃到一半就是失敗。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanOutcome {
    Complete(Snapshot),
    Failed(String),
}

impl ScanOutcome {
    /// 呼叫端保證 `entries` 來自一次完整成功的列表，而且沒有同名多份的路徑。
    pub fn complete(entries: BTreeMap<String, Fingerprint>) -> ScanOutcome {
        ScanOutcome::Complete(Snapshot {
            entries,
            ambiguous: BTreeSet::new(),
        })
    }
    /// 一次完整成功的列表（[`crate::store::Store::list`] 的結果），連同同名多份的路徑。
    pub fn from_listing(listing: Listing) -> ScanOutcome {
        let (entries, ambiguous) = listing.into_parts();
        ScanOutcome::Complete(Snapshot { entries, ambiguous })
    }
    pub fn failed(why: impl Into<String>) -> ScanOutcome {
        ScanOutcome::Failed(why.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Abort {
    LocalScanFailed(String),
    RemoteScanFailed(String),
}

/// 一項要做的事，連同規劃當下看到的前提。
///
/// 執行方**必須**在動手前再看一次現況（本機、雲端、樞紐狀態），和這裡記的不一樣就跳過、
/// 留待下一輪重新規劃。為什麼：樞紐的兩組同步是用同一份掃描結果各自規劃的，
/// 先執行的那組可能已經改了樞紐這份；後執行的那組若照舊計畫動手，就會對「已經變了的檔案」
/// 做出「它沒變」時才該做的事（例如把剛從另一朵雲下載回來的新版本又進了回收）。
///
/// 執行順序也有規定：**動作 → 樞紐效果 → 基準**。崩潰在中間時，基準還是舊的，
/// 下一輪會重新推出同樣的動作與效果；若先清基準，效果就可能永遠丟失
/// （例如「雲端刪了」沒傳給另一朵雲）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub path: String,
    pub decision: PairDecision,
    pub seen_local: Option<Fingerprint>,
    pub seen_remote: Option<Fingerprint>,
    pub seen_hub: Option<HubState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoundPlan {
    /// 掃描失敗：本輪不做任何事。
    Aborted(Abort),
    /// 大量變動保險絲跳了：本輪不做任何事，等使用者看過、確認那是真的（見 [`crate::sync::guard`]）。
    /// 只有 `Guard::plan` 會回這個；底層 [`plan_round`] 沒有保險絲。
    Halted(Vec<Trip>),
    /// 要做的事。已排好順序：先傳輸、再更新基準、最後才回收、問題殿後。
    Planned(Vec<Planned>),
}

fn rank(a: &Action) -> u8 {
    match a {
        Action::UploadLocalKeepRemoteOld
        | Action::DownloadRemoteRecycleLocalOld
        | Action::ReuploadLocalOverDelete
        | Action::RedownloadRemoteOverDelete
        | Action::UploadNew
        | Action::DownloadNew => 0,
        Action::None
        | Action::UpdateBaselineOnly
        | Action::PairSetBaseline
        | Action::DropBaseline => 1,
        Action::RecycleLocal | Action::RecycleRemote => 2,
        Action::Problem(_) => 3,
    }
}

/// 規劃時需要的、跟這組同步綁在一起的設定。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlanConfig {
    /// 本機同步根目錄（含磁碟機代號）的長度，UTF-16 單位，例如 `D:\Sync` 是 7。
    /// 用來檢查「要下載到本機」的路徑會不會超過 MAX_PATH（[`names::check_local_name`]）。
    /// 預設 0＝不計根目錄；正式流程要填真實長度。
    pub local_root_len: usize,
}

/// 沒有保險絲、沒有二次確認的底層規劃：決策表加上碰撞／檔名檢查。
/// 根目錄長度當作 0（見 [`PlanConfig`]）；正式流程走 [`crate::sync::guard::Guard::plan`]。
pub fn plan_round(
    kind: PairKind,
    hub: &dyn HubView,
    baselines: &BTreeMap<String, Baseline>,
    local: &ScanOutcome,
    remote: &ScanOutcome,
) -> RoundPlan {
    plan_round_with(kind, hub, baselines, local, remote, PlanConfig::default())
}

pub fn plan_round_with(
    kind: PairKind,
    hub: &dyn HubView,
    baselines: &BTreeMap<String, Baseline>,
    local: &ScanOutcome,
    remote: &ScanOutcome,
    cfg: PlanConfig,
) -> RoundPlan {
    match snapshots(local, remote) {
        Ok((l, r)) => RoundPlan::Planned(plan_snapshots(kind, hub, baselines, l, r, cfg)),
        Err(abort) => RoundPlan::Aborted(abort),
    }
}

/// 兩側都掃描成功才有快照；任何一側失敗就是中止（先報本機）。
pub(crate) fn snapshots<'a>(
    local: &'a ScanOutcome,
    remote: &'a ScanOutcome,
) -> Result<(&'a Snapshot, &'a Snapshot), Abort> {
    let l = match local {
        ScanOutcome::Complete(s) => s,
        ScanOutcome::Failed(e) => return Err(Abort::LocalScanFailed(e.clone())),
    };
    let r = match remote {
        ScanOutcome::Complete(s) => s,
        ScanOutcome::Failed(e) => return Err(Abort::RemoteScanFailed(e.clone())),
    };
    Ok((l, r))
}

/// 兩側都掃描成功之後的規劃本體。
pub(crate) fn plan_snapshots(
    kind: PairKind,
    hub: &dyn HubView,
    baselines: &BTreeMap<String, Baseline>,
    l: &Snapshot,
    r: &Snapshot,
    cfg: PlanConfig,
) -> Vec<Planned> {
    // 這一輪「看見」的所有路徑（兩側、明確的與模糊的），拿來找擠在一起的名字。
    // 只有基準裡有、兩側都沒看見的路徑不算——它們不會被寫到任何地方。
    let present: BTreeSet<&str> = l
        .entries
        .keys()
        .chain(l.ambiguous.iter())
        .chain(r.entries.keys())
        .chain(r.ambiguous.iter())
        .map(String::as_str)
        .collect();
    let clash = names::clashes(present.iter().copied());

    let mut paths: BTreeSet<&str> = baselines.keys().map(String::as_str).collect();
    paths.extend(present.iter().copied());

    let mut out: Vec<Planned> = Vec::new();
    for p in paths {
        let d = if l.is_ambiguous(p) || r.is_ambiguous(p) || clash.contains(p) {
            // 不能動：不論決策表怎麼說，整組原封不動。連樞紐效果也不記。
            blocked(Problem::NameCollision)
        } else {
            let d = decide_pair(kind, hub, p, baselines.get(p), l.get(p), r.get(p));
            match names::check_local_name(p, cfg.local_root_len) {
                Err(bad) if d.action.writes_local() => blocked(Problem::BadLocalName(bad)),
                _ => d,
            }
        };
        // 沒事可做、也沒有樞紐要記的，就不列。
        if d.action == Action::None && d.effect == HubEffect::None {
            continue;
        }
        out.push(Planned {
            path: p.to_string(),
            decision: d,
            seen_local: l.get(p).cloned(),
            seen_remote: r.get(p).cloned(),
            seen_hub: hub.state(p),
        });
    }
    out.sort_by_key(|x| rank(&x.decision.action)); // 穩定排序，同級維持路徑順序
    out
}

fn blocked(why: Problem) -> PairDecision {
    PairDecision {
        action: Action::Problem(why),
        effect: HubEffect::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::HashKind::Md5;
    use crate::sync::decision::Problem;
    use crate::sync::hub::{Hub, MemJournal};

    fn fp(c: &[u8]) -> Fingerprint {
        Fingerprint::of_bytes(c, 1, &[Md5])
    }
    fn base(c: &[u8]) -> Baseline {
        Baseline {
            local: fp(c),
            remote: fp(c),
        }
    }
    fn scan(items: &[(&str, &[u8])]) -> ScanOutcome {
        ScanOutcome::complete(items.iter().map(|(p, c)| (p.to_string(), fp(c))).collect())
    }
    fn hub() -> Hub<MemJournal> {
        Hub::new(MemJournal::new())
    }
    fn baselines(items: &[(&str, &[u8])]) -> BTreeMap<String, Baseline> {
        items
            .iter()
            .map(|(p, c)| (p.to_string(), base(c)))
            .collect()
    }
    fn actions(plan: &RoundPlan) -> Vec<(String, Action)> {
        match plan {
            RoundPlan::Planned(v) => v
                .iter()
                .map(|x| (x.path.clone(), x.decision.action.clone()))
                .collect(),
            RoundPlan::Aborted(a) => panic!("不該中止: {a:?}"),
            RoundPlan::Halted(t) => panic!("不該跳保險絲: {t:?}"),
        }
    }

    #[test]
    fn failed_local_scan_aborts_with_zero_actions_even_when_baselines_exist() {
        let b = baselines(&[("a", b"1"), ("b", b"2"), ("c", b"3")]);
        let r = scan(&[("a", b"1"), ("b", b"2"), ("c", b"3")]);
        let p = plan_round(
            PairKind::Plain,
            &hub(),
            &b,
            &ScanOutcome::failed("磁碟離線"),
            &r,
        );
        assert_eq!(
            p,
            RoundPlan::Aborted(Abort::LocalScanFailed("磁碟離線".into()))
        );
    }

    #[test]
    fn failed_remote_scan_aborts_with_zero_actions() {
        let b = baselines(&[("a", b"1")]);
        let l = scan(&[("a", b"1")]);
        let p = plan_round(PairKind::Plain, &hub(), &b, &l, &ScanOutcome::failed("429"));
        assert_eq!(p, RoundPlan::Aborted(Abort::RemoteScanFailed("429".into())));
    }

    #[test]
    fn successful_empty_scan_is_a_real_delete_not_a_failure() {
        // 對照組：掃描成功、結果是空的 → 使用者真的清空了本機 → 雲端那份進回收。
        let b = baselines(&[("a", b"1")]);
        let p = plan_round(
            PairKind::Plain,
            &hub(),
            &b,
            &scan(&[]),
            &scan(&[("a", b"1")]),
        );
        assert_eq!(actions(&p), vec![("a".to_string(), Action::RecycleRemote)]);
    }

    #[test]
    fn plans_the_union_of_baseline_local_and_remote_paths() {
        let b = baselines(&[("gone-both", b"1")]);
        let l = scan(&[("only-local", b"2")]);
        let r = scan(&[("only-remote", b"3")]);
        let got = actions(&plan_round(PairKind::Plain, &hub(), &b, &l, &r));
        assert!(got.contains(&("gone-both".to_string(), Action::DropBaseline)));
        assert!(got.contains(&("only-local".to_string(), Action::UploadNew)));
        assert!(got.contains(&("only-remote".to_string(), Action::DownloadNew)));
        assert_eq!(got.len(), 3);
    }

    #[test]
    fn unchanged_paths_are_not_listed() {
        let b = baselines(&[("a", b"1")]);
        let s = scan(&[("a", b"1")]);
        assert_eq!(
            actions(&plan_round(PairKind::Plain, &hub(), &b, &s, &s)),
            vec![]
        );
    }

    #[test]
    fn transfers_come_before_recycles_and_problems_last() {
        let b = baselines(&[("r", b"1"), ("p", b"1"), ("u", b"1")]);
        // r：本機刪了（回收雲端）；p：兩邊都改且不同（問題）；u：本機改了（上傳）。
        let l = scan(&[("p", b"a"), ("u", b"2")]);
        let r = scan(&[("r", b"1"), ("p", b"b"), ("u", b"1")]);
        let got = actions(&plan_round(PairKind::Plain, &hub(), &b, &l, &r));
        let order: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(order, vec!["u", "r", "p"]);
        assert_eq!(got[2].1, Action::Problem(Problem::BothChangedDiffer));
    }

    #[test]
    fn planned_items_carry_the_state_they_were_planned_against() {
        let b = baselines(&[("a", b"1")]);
        let l = scan(&[("a", b"2")]);
        let r = scan(&[("a", b"1")]);
        match plan_round(PairKind::Plain, &hub(), &b, &l, &r) {
            RoundPlan::Planned(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(v[0].seen_local, Some(fp(b"2")));
                assert_eq!(v[0].seen_remote, Some(fp(b"1")));
                assert_eq!(v[0].seen_hub, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn hub_effects_are_listed_even_when_action_is_none() {
        // 本機有檔、紀錄卻是「已移出」→ 動作是 None，但要校正紀錄，所以仍列出。
        use crate::sync::hub::{HubEntry, HubState, Journal};
        let mut j = MemJournal::new();
        j.put(
            "a",
            HubEntry {
                state: HubState::MovedOut,
                verified: None,
                expect: None,
            },
        )
        .unwrap();
        let h = Hub::new(j);
        let b = baselines(&[("a", b"1")]);
        let s = scan(&[("a", b"1")]);
        let p = plan_round(PairKind::Hub, &h, &b, &s, &s);
        match p {
            RoundPlan::Planned(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(
                    v[0].decision,
                    PairDecision {
                        action: Action::None,
                        effect: HubEffect::Touch
                    }
                );
            }
            other => panic!("{other:?}"),
        }
    }

    // ---- 同名多份／大小寫碰撞／檔名 ----

    use crate::names::BadName;
    use crate::store::Listing;

    fn scan_listing(l: Listing) -> ScanOutcome {
        ScanOutcome::from_listing(l)
    }
    fn only(plan: &RoundPlan, path: &str) -> Action {
        let v = actions(plan);
        let hits: Vec<_> = v.iter().filter(|(p, _)| p == path).collect();
        assert_eq!(hits.len(), 1, "{path} 應該剛好出現一次: {v:?}");
        hits[0].1.clone()
    }

    #[test]
    fn a_duplicate_named_remote_file_is_blocked_not_read_as_deleted() {
        // 基準裡有 a，本機沒變。雲端同名兩份 → 絕不能被讀成「雲端刪了」而把本機那份進回收。
        let b = baselines(&[("a", b"1"), ("z", b"9")]);
        let l = scan(&[("a", b"1"), ("z", b"9")]);
        let mut rl = Listing::new();
        rl.push("a", fp(b"1"));
        rl.push("a", fp(b"2"));
        rl.push("z", fp(b"9"));
        let p = plan_round(PairKind::Plain, &hub(), &b, &l, &scan_listing(rl));
        assert_eq!(
            actions(&p),
            vec![("a".to_string(), Action::Problem(Problem::NameCollision))]
        );
    }

    #[test]
    fn control_the_same_path_simply_missing_is_a_remote_delete() {
        // 對照組：同樣的情形，但雲端是「真的沒有」→ 本機進回收。
        // 兩個測試差在「看見模糊」這一個條件，證明上面的保護是它帶來的。
        let b = baselines(&[("a", b"1"), ("z", b"9")]);
        let l = scan(&[("a", b"1"), ("z", b"9")]);
        let r = scan(&[("z", b"9")]);
        let p = plan_round(PairKind::Plain, &hub(), &b, &l, &r);
        assert_eq!(only(&p, "a"), Action::RecycleLocal);
    }

    #[test]
    fn a_duplicate_named_local_file_is_blocked_too() {
        let b = baselines(&[("a", b"1")]);
        let mut ll = Listing::new();
        ll.mark_ambiguous("a");
        let r = scan(&[("a", b"1")]);
        let p = plan_round(PairKind::Plain, &hub(), &b, &scan_listing(ll), &r);
        assert_eq!(only(&p, "a"), Action::Problem(Problem::NameCollision));
    }

    #[test]
    fn ambiguous_path_without_baseline_is_not_downloaded_or_uploaded() {
        let mut rl = Listing::new();
        rl.push("n", fp(b"1"));
        rl.push("n", fp(b"2"));
        let p = plan_round(
            PairKind::Plain,
            &hub(),
            &BTreeMap::new(),
            &scan(&[]),
            &scan_listing(rl),
        );
        assert_eq!(only(&p, "n"), Action::Problem(Problem::NameCollision));
    }

    #[test]
    fn case_variants_across_the_two_sides_are_both_blocked() {
        // 本機（NTFS，不分大小寫）有 Foo.txt，雲端（Drive）新出現 foo.txt。
        // 各自照決策表會「上傳 Foo.txt」和「下載 foo.txt」——下載會蓋掉或擠進本機那個檔案。
        let l = scan(&[("Foo.txt", b"local")]);
        let r = scan(&[("foo.txt", b"remote")]);
        let p = plan_round(PairKind::Plain, &hub(), &BTreeMap::new(), &l, &r);
        assert_eq!(only(&p, "Foo.txt"), Action::Problem(Problem::NameCollision));
        assert_eq!(only(&p, "foo.txt"), Action::Problem(Problem::NameCollision));
        // 對照：底層決策表單看各路徑，會排出兩個傳輸。
        use crate::sync::pair::decide_pair;
        let h = hub();
        let up = decide_pair(
            PairKind::Plain,
            &h,
            "Foo.txt",
            None,
            Some(&fp(b"local")),
            None,
        );
        let down = decide_pair(
            PairKind::Plain,
            &h,
            "foo.txt",
            None,
            None,
            Some(&fp(b"remote")),
        );
        assert_eq!(up.action, Action::UploadNew);
        assert_eq!(down.action, Action::DownloadNew);
    }

    #[test]
    fn a_synced_file_is_blocked_while_a_case_variant_exists_but_nothing_is_lost() {
        // Foo.txt 兩邊一致；雲端又多了 foo.txt。兩個都擋（這樣才不會在碰撞存在時
        // 對 Foo.txt 做任何事），Foo.txt 本身不會被動。
        let b = baselines(&[("Foo.txt", b"1")]);
        let l = scan(&[("Foo.txt", b"1")]);
        let r = scan(&[("Foo.txt", b"1"), ("foo.txt", b"2")]);
        let p = plan_round(PairKind::Plain, &hub(), &b, &l, &r);
        assert_eq!(only(&p, "Foo.txt"), Action::Problem(Problem::NameCollision));
        assert_eq!(only(&p, "foo.txt"), Action::Problem(Problem::NameCollision));
    }

    #[test]
    fn collisions_are_resolved_as_soon_as_the_variant_is_gone() {
        let b = baselines(&[("Foo.txt", b"1")]);
        let s = scan(&[("Foo.txt", b"1")]);
        assert_eq!(
            actions(&plan_round(PairKind::Plain, &hub(), &b, &s, &s)),
            vec![]
        );
    }

    #[test]
    fn a_baseline_only_path_does_not_join_a_clash() {
        // Foo.txt 只剩基準（兩邊都沒了）；本機新增 foo.txt。基準不會寫到任何地方，所以不算碰撞。
        let b = baselines(&[("Foo.txt", b"1")]);
        let l = scan(&[("foo.txt", b"2")]);
        let r = scan(&[]);
        let got = actions(&plan_round(PairKind::Plain, &hub(), &b, &l, &r));
        assert!(got.contains(&("Foo.txt".to_string(), Action::DropBaseline)));
        assert!(got.contains(&("foo.txt".to_string(), Action::UploadNew)));
    }

    #[test]
    fn same_case_folder_variants_block_the_files_under_them() {
        let l = scan(&[]);
        let r = scan(&[
            ("Photos/a.jpg", b"1"),
            ("photos/b.jpg", b"2"),
            ("other/c", b"3"),
        ]);
        let got = actions(&plan_round(
            PairKind::Plain,
            &hub(),
            &BTreeMap::new(),
            &l,
            &r,
        ));
        assert_eq!(
            got,
            vec![
                ("other/c".to_string(), Action::DownloadNew),
                (
                    "Photos/a.jpg".to_string(),
                    Action::Problem(Problem::NameCollision)
                ),
                (
                    "photos/b.jpg".to_string(),
                    Action::Problem(Problem::NameCollision)
                ),
            ]
        );
    }

    #[test]
    fn file_versus_folder_with_the_same_name_is_blocked() {
        let l = scan(&[("a", b"file")]);
        let r = scan(&[("a/b", b"inside")]);
        let got = actions(&plan_round(
            PairKind::Plain,
            &hub(),
            &BTreeMap::new(),
            &l,
            &r,
        ));
        assert_eq!(
            got,
            vec![
                ("a".to_string(), Action::Problem(Problem::NameCollision)),
                ("a/b".to_string(), Action::Problem(Problem::NameCollision)),
            ]
        );
    }

    #[test]
    fn blocked_paths_never_carry_a_hub_effect() {
        // 樞紐：已移出、雲端同名多份。不能記「已刪除」（那會讓另一朵雲的副本進回收）。
        use crate::sync::hub::{HubEntry, HubState, Journal};
        let mut j = MemJournal::new();
        j.put(
            "a",
            HubEntry {
                state: HubState::MovedOut,
                verified: None,
                expect: None,
            },
        )
        .unwrap();
        let h = Hub::new(j);
        let b = baselines(&[("a", b"1")]);
        let mut rl = Listing::new();
        rl.mark_ambiguous("a");
        let p = plan_round(PairKind::Hub, &h, &b, &scan(&[]), &scan_listing(rl));
        match p {
            RoundPlan::Planned(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(
                    v[0].decision,
                    PairDecision {
                        action: Action::Problem(Problem::NameCollision),
                        effect: HubEffect::None
                    }
                );
                assert_eq!(v[0].seen_hub, Some(HubState::MovedOut));
                assert_eq!(v[0].seen_remote, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_remote_name_windows_cannot_create_is_not_downloaded() {
        let r = scan(&[
            ("ok/fine.txt", b"1"),
            ("dir/NUL.txt", b"2"),
            ("../escape", b"3"),
            ("a\\b", b"4"),
            ("trail.", b"5"),
        ]);
        let got = actions(&plan_round(
            PairKind::Plain,
            &hub(),
            &BTreeMap::new(),
            &scan(&[]),
            &r,
        ));
        let find = |p: &str| got.iter().find(|(x, _)| x == p).unwrap().1.clone();
        assert_eq!(find("ok/fine.txt"), Action::DownloadNew);
        assert_eq!(
            find("dir/NUL.txt"),
            Action::Problem(Problem::BadLocalName(BadName::ReservedDeviceName))
        );
        assert_eq!(
            find("../escape"),
            Action::Problem(Problem::BadLocalName(BadName::DotComponent))
        );
        assert_eq!(
            find("a\\b"),
            Action::Problem(Problem::BadLocalName(BadName::InvalidChar('\\')))
        );
        assert_eq!(
            find("trail."),
            Action::Problem(Problem::BadLocalName(BadName::TrailingDotOrSpace))
        );
    }

    #[test]
    fn a_bad_name_only_blocks_writes_to_the_local_side() {
        // 本機已經有這個檔（檔案系統收過它）→ 上傳是讀本機，不受 Windows 建檔規則影響。
        let l = scan(&[("CON", b"x")]);
        let p = plan_round(PairKind::Plain, &hub(), &BTreeMap::new(), &l, &scan(&[]));
        assert_eq!(only(&p, "CON"), Action::UploadNew);
    }

    #[test]
    fn bad_name_also_blocks_overwriting_downloads() {
        // 雲端改了（本機沒變）→ 本來是 DownloadRemoteRecycleLocalOld；名字有問題照擋。
        let b = baselines(&[("x:y", b"1")]);
        let l = scan(&[("x:y", b"1")]);
        let r = scan(&[("x:y", b"2")]);
        let p = plan_round(PairKind::Plain, &hub(), &b, &l, &r);
        assert_eq!(
            only(&p, "x:y"),
            Action::Problem(Problem::BadLocalName(BadName::InvalidChar(':')))
        );
    }

    #[test]
    fn bad_name_also_blocks_restoring_a_download_over_a_local_delete() {
        // 本機刪了、雲端改了 → 改的贏，要把雲端新版下載回本機（RedownloadRemoteOverDelete）；名字有問題照擋。
        let b = baselines(&[("x:y", b"1")]);
        let p = plan_round(
            PairKind::Plain,
            &hub(),
            &b,
            &scan(&[]),
            &scan(&[("x:y", b"2")]),
        );
        assert_eq!(
            only(&p, "x:y"),
            Action::Problem(Problem::BadLocalName(BadName::InvalidChar(':')))
        );
        // 對照：名字沒問題時，同一個情境就是補回本機。
        let b = baselines(&[("x_y", b"1")]);
        let p = plan_round(
            PairKind::Plain,
            &hub(),
            &b,
            &scan(&[]),
            &scan(&[("x_y", b"2")]),
        );
        assert_eq!(only(&p, "x_y"), Action::RedownloadRemoteOverDelete);
    }

    #[test]
    fn root_length_decides_whether_a_long_path_may_be_written() {
        let long = format!("{}/{}", "d".repeat(125), "f".repeat(125)); // 251
        let r = scan(&[(long.as_str(), b"x")]);
        let at = |root| {
            actions(&plan_round_with(
                PairKind::Plain,
                &hub(),
                &BTreeMap::new(),
                &scan(&[]),
                &r,
                PlanConfig {
                    local_root_len: root,
                },
            ))
        };
        assert_eq!(at(7)[0].1, Action::DownloadNew);
        assert_eq!(
            at(8)[0].1,
            Action::Problem(Problem::BadLocalName(BadName::TooLong))
        );
    }

    #[test]
    fn from_listing_keeps_entries_and_ambiguity() {
        let mut l = Listing::new();
        l.push("a", fp(b"1"));
        l.push("b", fp(b"1"));
        l.push("b", fp(b"2"));
        match scan_listing(l) {
            ScanOutcome::Complete(s) => {
                assert!(s.get("a").is_some());
                assert!(s.get("b").is_none());
                assert!(s.is_ambiguous("b"));
                assert!(s.is_seen("a") && s.is_seen("b") && !s.is_seen("c"));
                assert_eq!(s.len(), 2);
                assert!(!s.is_empty());
            }
            ScanOutcome::Failed(_) => unreachable!(),
        }
        match scan(&[]) {
            ScanOutcome::Complete(s) => assert!(s.is_empty()),
            ScanOutcome::Failed(_) => unreachable!(),
        }
    }
}
