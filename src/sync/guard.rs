//! 守門員：把兩道「跨輪」的保險套在一組同步的每一輪規劃上（§2.8）。
//!
//! [`plan_round`](crate::sync::round::plan_round) 只看這一輪的兩份掃描結果，做決策表加碰撞／檔名檢查。
//! 但有兩類錯誤光看這一輪看不出來，必須有記憶：
//!
//! 1. **大量變動保險絲**（[`crate::sync::breaker`]）：某一側一次消失了一大半、或全部都變了——
//!    多半是換帳號、列表殘缺、外接硬碟沒接上、時區改了，而不是你真的這麼做。整輪不動，回
//!    [`RoundPlan::Halted`]，等你確認（[`Guard::approve_next_round`]）。
//! 2. **雲端消失的二次確認**（[`crate::sync::confirm`]）：「雲端這次沒看見它」要連續多次、隔一段時間、
//!    而且不是我們自己剛寫完，才當成「雲端刪了」。否則列表延遲一次，剛上傳的檔案就被當成雲端刪掉、
//!    本機那份進回收，樞紐還會把另一朵雲的副本也一起進回收。
//!
//! 一組同步（樞紐的兩條腿各算一組）一個 `Guard`，跨輪保存。順序固定：
//! 掃描失敗 → 整輪中止（不碰帳本）；完整掃描 → 先記帳 → 保險絲 → 規劃 → 濾掉還沒確認的「雲端消失」。
//!
//! 執行方的義務：每一次**成功寫入雲端**（上傳、覆寫、恢復，包括崩潰復原時補完的）都要呼叫
//! [`Guard::wrote`]，否則寬限期不起作用。

use crate::model::Baseline;
use crate::sync::breaker::{self, BreakerLimits};
use crate::sync::confirm::{AbsenceLedger, ConfirmPolicy};
use crate::sync::decision::Action;
use crate::sync::hub::HubView;
use crate::sync::pair::PairKind;
use crate::sync::round::{plan_snapshots, snapshots, PlanConfig, Planned, RoundPlan, ScanOutcome};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardConfig {
    pub plan: PlanConfig,
    /// `None`＝不設保險絲。
    pub breaker: Option<BreakerLimits>,
    pub confirm: ConfirmPolicy,
}

impl GuardConfig {
    /// 正式用的預設值（兩個門檻都是待 M0 實測的猜測）。`local_root_len`＝本機同步根目錄的長度。
    pub const fn standard(local_root_len: usize) -> GuardConfig {
        GuardConfig {
            plan: PlanConfig { local_root_len },
            breaker: Some(BreakerLimits::DEFAULT),
            confirm: ConfirmPolicy::DEFAULT,
        }
    }
    /// 兩道保險都關掉：行為等同底層 `plan_round`。測試與對照組用。
    pub const OFF: GuardConfig = GuardConfig {
        plan: PlanConfig { local_root_len: 0 },
        breaker: None,
        confirm: ConfirmPolicy::IMMEDIATE,
    };
}

pub struct Guard {
    cfg: GuardConfig,
    ledger: AbsenceLedger,
    approved: bool,
    held: Vec<String>,
}

impl Guard {
    pub fn new(cfg: GuardConfig) -> Guard {
        Guard::restore(cfg, AbsenceLedger::new())
    }

    /// 重開之後接回存起來的帳本。
    pub fn restore(cfg: GuardConfig, ledger: AbsenceLedger) -> Guard {
        Guard {
            cfg,
            ledger,
            approved: false,
            held: Vec::new(),
        }
    }

    pub fn config(&self) -> &GuardConfig {
        &self.cfg
    }

    pub fn ledger(&self) -> &AbsenceLedger {
        &self.ledger
    }

    /// 最近一次 [`Guard::plan`] 擋下來、等二次確認的路徑（介面可以顯示「N 項等待確認」）。
    pub fn held_back(&self) -> &[String] {
        &self.held
    }

    /// 使用者看過保險絲的警告、確認那是真的：**下一輪完整掃描**不檢查保險絲，用完即失效。
    /// （二次確認不受影響——保險絲跳著的那幾輪帳本照記，所以通常下一輪就已經確認過了。）
    pub fn approve_next_round(&mut self) {
        self.approved = true;
    }

    /// 我們剛在雲端寫了這個路徑（`at`＝寫入完成的時間）。
    pub fn wrote(&mut self, path: &str, at: i64) {
        self.ledger.wrote(path, at);
    }

    pub fn plan(
        &mut self,
        kind: PairKind,
        hub: &dyn HubView,
        baselines: &BTreeMap<String, Baseline>,
        local: &ScanOutcome,
        remote: &ScanOutcome,
        now: i64,
    ) -> RoundPlan {
        self.held.clear();
        let (l, r) = match snapshots(local, remote) {
            Ok(x) => x,
            Err(abort) => return RoundPlan::Aborted(abort),
        };

        self.ledger.observe(baselines, r, now, &self.cfg.confirm);

        let approved = std::mem::take(&mut self.approved);
        if let (Some(limits), false) = (&self.cfg.breaker, approved) {
            let trips = breaker::check(kind, hub, baselines, l, r, limits);
            if !trips.is_empty() {
                return RoundPlan::Halted(trips);
            }
        }

        let mut items = plan_snapshots(kind, hub, baselines, l, r, self.cfg.plan);
        let mut held = Vec::new();
        items.retain(|it| {
            let wait = self.awaiting_confirmation(it, baselines, now);
            if wait {
                held.push(it.path.clone());
            }
            !wait
        });
        self.held = held;
        RoundPlan::Planned(items)
    }

    /// 「雲端消失 → 動手」的結論，還沒確認？
    fn awaiting_confirmation(
        &self,
        it: &Planned,
        baselines: &BTreeMap<String, Baseline>,
        now: i64,
    ) -> bool {
        matches!(
            it.decision.action,
            Action::RecycleLocal | Action::DropBaseline
        ) && it.seen_remote.is_none()
            && baselines.contains_key(&it.path)
            && !self.ledger.confirmed(&it.path, now, &self.cfg.confirm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Fingerprint, HashKind};
    use crate::store::Listing;
    use crate::sync::breaker::{Side, TripKind};
    use crate::sync::decision::Problem;
    use crate::sync::hub::{Hub, HubEntry, HubState, Journal, MemJournal};
    use crate::sync::pair::{HubEffect, PairDecision};

    fn fp(c: &[u8]) -> Fingerprint {
        Fingerprint::of_bytes(c, 1, &[HashKind::Md5])
    }
    fn base1(p: &str, c: &[u8]) -> (String, Baseline) {
        (
            p.to_string(),
            Baseline {
                local: fp(c),
                remote: fp(c),
            },
        )
    }
    fn scan(items: &[(&str, &[u8])]) -> ScanOutcome {
        ScanOutcome::complete(items.iter().map(|(p, c)| (p.to_string(), fp(c))).collect())
    }
    fn hub() -> Hub<MemJournal> {
        Hub::new(MemJournal::new())
    }
    fn acts(plan: &RoundPlan) -> Vec<(String, Action)> {
        match plan {
            RoundPlan::Planned(v) => v
                .iter()
                .map(|x| (x.path.clone(), x.decision.action.clone()))
                .collect(),
            other => panic!("{other:?}"),
        }
    }
    fn std_cfg() -> GuardConfig {
        // 保險絲關掉，單獨測二次確認。
        GuardConfig {
            breaker: None,
            ..GuardConfig::standard(0)
        }
    }

    #[test]
    fn a_failed_scan_aborts_and_leaves_the_ledger_alone() {
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let mut g = Guard::new(std_cfg());
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &scan(&[("a", b"1")]),
            &ScanOutcome::failed("429"),
            1_000,
        );
        assert!(matches!(p, RoundPlan::Aborted(_)));
        assert_eq!(
            g.ledger().absence("a"),
            None,
            "失敗的掃描不是『沒看見』的證據"
        );
        // 本機失敗也一樣，而且先報本機。
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &ScanOutcome::failed("disk"),
            &ScanOutcome::failed("429"),
            1_000,
        );
        assert!(matches!(
            p,
            RoundPlan::Aborted(crate::sync::round::Abort::LocalScanFailed(_))
        ));
    }

    #[test]
    fn a_failed_scan_in_between_does_not_reset_or_count() {
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let l = scan(&[("a", b"1")]);
        let mut g = Guard::new(std_cfg());
        g.plan(PairKind::Plain, &hub(), &b, &l, &scan(&[]), 1_000);
        g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &l,
            &ScanOutcome::failed("x"),
            1_300,
        );
        assert_eq!(g.ledger().absence("a").unwrap().rounds, 1);
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &scan(&[]), 1_700);
        assert_eq!(acts(&p), vec![("a".to_string(), Action::RecycleLocal)]);
    }

    #[test]
    fn remote_disappearance_waits_for_confirmation_then_goes_through() {
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let l = scan(&[("a", b"1")]);
        let r = scan(&[]);
        let mut g = Guard::new(std_cfg());
        // 第一次看不見：什麼都不做（也沒有任何待處理項），但記著「有一項在等」。
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_000);
        assert_eq!(acts(&p), vec![]);
        assert_eq!(g.held_back(), ["a".to_string()]);
        // 第二次但隔太近：還是不動。
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_100);
        assert_eq!(acts(&p), vec![]);
        // 隔夠了：本機那份才進回收。
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_600);
        assert_eq!(acts(&p), vec![("a".to_string(), Action::RecycleLocal)]);
        assert!(g.held_back().is_empty());
    }

    #[test]
    fn control_without_the_guard_one_sighting_recycles_the_local_copy() {
        // 對照組：同樣的輸入，關掉二次確認，第一次就動手。
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let mut g = Guard::new(GuardConfig::OFF);
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &scan(&[("a", b"1")]),
            &scan(&[]),
            1_000,
        );
        assert_eq!(acts(&p), vec![("a".to_string(), Action::RecycleLocal)]);
    }

    #[test]
    fn a_file_we_just_uploaded_is_not_taken_for_deleted_while_the_listing_lags() {
        // 剛上傳完（t=1000）、基準剛寫好；之後的列表一直（延遲）看不到它。
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let l = scan(&[("a", b"1")]);
        let r = scan(&[]);
        let mut g = Guard::new(std_cfg());
        g.wrote("a", 1_000);
        for t in [1_100, 1_800, 2_600, 3_500, 4_500] {
            let p = g.plan(PairKind::Plain, &hub(), &b, &l, &r, t);
            assert_eq!(acts(&p), vec![], "t={t}");
        }
        // 寬限期（3600）一過，還是看不到 → 從頭數兩次。
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &r, 4_600);
        assert_eq!(acts(&p), vec![]);
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &r, 5_200);
        assert_eq!(acts(&p), vec![("a".to_string(), Action::RecycleLocal)]);
    }

    #[test]
    fn both_gone_baseline_cleanup_waits_too() {
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let mut g = Guard::new(std_cfg());
        let e = scan(&[]);
        assert_eq!(
            acts(&g.plan(PairKind::Plain, &hub(), &b, &e, &e, 1_000)),
            vec![]
        );
        assert_eq!(
            acts(&g.plan(PairKind::Plain, &hub(), &b, &e, &e, 1_600)),
            vec![("a".to_string(), Action::DropBaseline)]
        );
    }

    #[test]
    fn edits_beat_a_vanished_remote_without_waiting() {
        // 本機改過、雲端看不到：改的贏，補傳。不等確認（補傳不破壞任何東西）。
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let mut g = Guard::new(std_cfg());
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &scan(&[("a", b"2")]),
            &scan(&[]),
            1_000,
        );
        assert_eq!(
            acts(&p),
            vec![("a".to_string(), Action::ReuploadLocalOverDelete)]
        );
    }

    #[test]
    fn only_remote_disappearance_is_gated_not_local_deletes_or_transfers() {
        let b: BTreeMap<_, _> = [base1("del-local", b"1"), base1("up", b"1")].into();
        let l = scan(&[("up", b"2"), ("new", b"n")]);
        let r = scan(&[("del-local", b"1"), ("up", b"1"), ("dl", b"d")]);
        let mut g = Guard::new(std_cfg());
        let got = acts(&g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_000));
        assert!(got.contains(&("del-local".to_string(), Action::RecycleRemote)));
        assert!(got.contains(&("up".to_string(), Action::UploadLocalKeepRemoteOld)));
        assert!(got.contains(&("new".to_string(), Action::UploadNew)));
        assert!(got.contains(&("dl".to_string(), Action::DownloadNew)));
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn a_hub_cascade_is_held_back_until_the_disappearance_is_confirmed() {
        // 樞紐：已移出，雲端 A 的副本「看不見」。沒有二次確認會記「已刪除」，讓雲端 B 的副本進回收。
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
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let e = scan(&[]);
        let mut g = Guard::new(std_cfg());
        assert_eq!(acts(&g.plan(PairKind::Hub, &h, &b, &e, &e, 1_000)), vec![]);
        // 對照：第二次確認之後才出現「清基準＋記已刪除」。
        let p = g.plan(PairKind::Hub, &h, &b, &e, &e, 1_600);
        match p {
            RoundPlan::Planned(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(v[0].decision.action, Action::DropBaseline);
                assert_eq!(v[0].decision.effect, HubEffect::MarkDeleted);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn collisions_and_names_still_apply_through_the_guard() {
        let mut g = Guard::new(GuardConfig::standard(0));
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &BTreeMap::new(),
            &scan(&[("Foo", b"1")]),
            &scan(&[("foo", b"2"), ("x:y", b"3")]),
            1_000,
        );
        let got = acts(&p);
        assert!(got.contains(&("Foo".to_string(), Action::Problem(Problem::NameCollision))));
        assert!(got.contains(&("foo".to_string(), Action::Problem(Problem::NameCollision))));
        assert!(got
            .iter()
            .any(|(p, a)| p == "x:y" && matches!(a, Action::Problem(Problem::BadLocalName(_)))));
    }

    // ---- 保險絲 ----

    fn many(n: usize) -> (BTreeMap<String, Baseline>, Vec<String>) {
        let names: Vec<String> = (0..n).map(|i| format!("f{i:02}")).collect();
        let b = names
            .iter()
            .map(|p| base1(p, p.as_bytes()))
            .collect::<BTreeMap<_, _>>();
        (b, names)
    }
    fn scan_n(names: &[String], keep: usize) -> ScanOutcome {
        let mut l = Listing::new();
        for (i, p) in names.iter().enumerate() {
            if i < keep {
                l.push(p.clone(), fp(p.as_bytes()));
            }
        }
        ScanOutcome::from_listing(l)
    }

    #[test]
    fn the_breaker_halts_the_whole_round_with_zero_actions() {
        let (b, names) = many(20);
        let mut g = Guard::new(GuardConfig::standard(0));
        // 本機清空了（外接硬碟沒接好、卻回了一份空列表）：不能把雲端 20 個檔案都進回收。
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &scan_n(&names, 0),
            &scan_n(&names, 20),
            1_000,
        );
        match p {
            RoundPlan::Halted(t) => {
                assert_eq!(t.len(), 1);
                assert_eq!(t[0].side, Side::Local);
                assert_eq!(
                    t[0].kind,
                    TripKind::MassVanish {
                        vanished: 20,
                        prior: 20
                    }
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn control_with_the_breaker_off_the_same_scan_plans_twenty_recycles() {
        let (b, names) = many(20);
        let mut g = Guard::new(GuardConfig {
            breaker: None,
            ..GuardConfig::standard(0)
        });
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &scan_n(&names, 0),
            &scan_n(&names, 20),
            1_000,
        );
        let got = acts(&p);
        assert_eq!(got.len(), 20);
        assert!(got.iter().all(|(_, a)| *a == Action::RecycleRemote));
    }

    #[test]
    fn approval_lets_exactly_one_round_through() {
        let (b, names) = many(20);
        let mut g = Guard::new(GuardConfig::standard(0));
        let (l, r) = (scan_n(&names, 0), scan_n(&names, 20));
        assert!(matches!(
            g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_000),
            RoundPlan::Halted(_)
        ));
        g.approve_next_round();
        assert_eq!(
            acts(&g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_100)).len(),
            20
        );
        // 用完即失效：同樣的情形下一輪又跳。
        assert!(matches!(
            g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_200),
            RoundPlan::Halted(_)
        ));
    }

    #[test]
    fn approval_is_not_burned_by_an_aborted_round() {
        let (b, names) = many(20);
        let mut g = Guard::new(GuardConfig::standard(0));
        let (l, r) = (scan_n(&names, 0), scan_n(&names, 20));
        g.approve_next_round();
        assert!(matches!(
            g.plan(
                PairKind::Plain,
                &hub(),
                &b,
                &l,
                &ScanOutcome::failed("x"),
                1_000
            ),
            RoundPlan::Aborted(_)
        ));
        assert_eq!(
            acts(&g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_100)).len(),
            20
        );
    }

    #[test]
    fn the_ledger_keeps_counting_while_the_breaker_is_tripped() {
        // 雲端整批消失、保險絲跳著那幾輪，帳本照記。使用者確認之後，通常不必再等二次確認。
        let (b, names) = many(20);
        let mut g = Guard::new(GuardConfig::standard(0));
        let (l, r) = (scan_n(&names, 20), scan_n(&names, 0));
        for t in [1_000, 1_700] {
            assert!(matches!(
                g.plan(PairKind::Plain, &hub(), &b, &l, &r, t),
                RoundPlan::Halted(_)
            ));
        }
        g.approve_next_round();
        let got = acts(&g.plan(PairKind::Plain, &hub(), &b, &l, &r, 2_400));
        assert_eq!(got.len(), 20);
        assert!(got.iter().all(|(_, a)| *a == Action::RecycleLocal));
    }

    #[test]
    fn approval_does_not_bypass_the_confirmation_of_a_first_sighting() {
        // 第一次就看見整批消失、使用者馬上批准：保險絲放行，但二次確認還是要等。
        let (b, names) = many(20);
        let mut g = Guard::new(GuardConfig::standard(0));
        g.approve_next_round();
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &scan_n(&names, 20),
            &scan_n(&names, 0),
            1_000,
        );
        assert_eq!(acts(&p), vec![]);
    }

    #[test]
    fn restore_resumes_the_count() {
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let l = scan(&[("a", b"1")]);
        let r = scan(&[]);
        let mut g = Guard::new(std_cfg());
        g.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_000);
        let saved = g.ledger().clone();
        drop(g);
        let mut g2 = Guard::restore(std_cfg(), saved);
        let p = g2.plan(PairKind::Plain, &hub(), &b, &l, &r, 1_600);
        assert_eq!(acts(&p), vec![("a".to_string(), Action::RecycleLocal)]);
    }

    #[test]
    fn held_back_describes_only_the_latest_round() {
        let names = [
            "f00", "f01", "f02", "f03", "f04", "f05", "f06", "f07", "f08", "f09", "f10", "f11",
        ];
        let b: BTreeMap<_, _> = names.iter().map(|n| base1(n, b"1")).collect();
        let all: Vec<(&str, &[u8])> = names.iter().map(|n| (*n, &b"1"[..])).collect();
        let l = scan(&all);
        let cfg = GuardConfig {
            breaker: Some(BreakerLimits::DEFAULT),
            ..GuardConfig::standard(0)
        };
        let mut g = Guard::new(cfg);
        // 第一輪：雲端少一個（1/12，不到一半）→ 照常規劃，這一個等確認。
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &scan(&all[1..]), 1_000);
        assert!(matches!(p, RoundPlan::Planned(_)));
        assert_eq!(g.held_back(), ["f00".to_string()]);
        // 雲端掃描失敗：整輪中止，沒有東西「等確認」，不能還顯示上一輪的。
        let p = g.plan(
            PairKind::Plain,
            &hub(),
            &b,
            &l,
            &ScanOutcome::failed("429"),
            1_100,
        );
        assert!(matches!(p, RoundPlan::Aborted(_)));
        assert!(g.held_back().is_empty());
        // 再擋下一個；接著雲端整個空了 → 保險絲跳、整輪不動，同樣不顯示舊的。
        g.plan(PairKind::Plain, &hub(), &b, &l, &scan(&all[1..]), 1_200);
        assert_eq!(g.held_back(), ["f00".to_string()]);
        let p = g.plan(PairKind::Plain, &hub(), &b, &l, &scan(&[]), 1_300);
        assert!(matches!(p, RoundPlan::Halted(_)));
        assert!(g.held_back().is_empty());
    }

    #[test]
    fn awaiting_confirmation_only_concerns_cloud_vanished_conclusions() {
        let g = Guard::new(std_cfg());
        let b: BTreeMap<_, _> = [base1("a", b"1")].into();
        let item = |action: Action, seen_remote: Option<Fingerprint>, path: &str| Planned {
            path: path.to_string(),
            decision: PairDecision {
                action,
                effect: HubEffect::None,
            },
            seen_local: Some(fp(b"1")),
            seen_remote,
            seen_hub: None,
        };
        // 「雲端消失」的兩種結論，帳本裡還沒有確認 → 等。
        assert!(g.awaiting_confirmation(&item(Action::RecycleLocal, None, "a"), &b, 1_000));
        assert!(g.awaiting_confirmation(&item(Action::DropBaseline, None, "a"), &b, 1_000));
        // 其他動作不歸它管。
        for a in [
            Action::None,
            Action::UploadNew,
            Action::DownloadNew,
            Action::RecycleRemote,
            Action::UpdateBaselineOnly,
            Action::PairSetBaseline,
            Action::ReuploadLocalOverDelete,
            Action::RedownloadRemoteOverDelete,
            Action::UploadLocalKeepRemoteOld,
            Action::DownloadRemoteRecycleLocalOld,
            Action::Problem(Problem::NameCollision),
        ] {
            assert!(
                !g.awaiting_confirmation(&item(a.clone(), None, "a"), &b, 1_000),
                "{a:?}"
            );
        }
        // 規劃當下雲端看得見：這不是「雲端消失」。
        assert!(!g.awaiting_confirmation(
            &item(Action::RecycleLocal, Some(fp(b"1")), "a"),
            &b,
            1_000
        ));
        // 基準裡沒有這個路徑：也不是「消失」。
        assert!(!g.awaiting_confirmation(&item(Action::RecycleLocal, None, "zzz"), &b, 1_000));
    }

    #[test]
    fn config_accessors_and_defaults() {
        let g = Guard::new(GuardConfig::standard(7));
        assert_eq!(g.config().plan.local_root_len, 7);
        assert_eq!(g.config().breaker, Some(BreakerLimits::DEFAULT));
        assert_eq!(g.config().confirm, ConfirmPolicy::DEFAULT);
        assert_eq!(GuardConfig::OFF.breaker, None);
        assert_eq!(GuardConfig::OFF.confirm, ConfirmPolicy::IMMEDIATE);
    }
}
