//! 大量變動保險絲（§2.8）。
//!
//! 同步最怕的不是一個檔案出錯，而是**一整批**同時出錯：換了雲端帳號、雲端 API 暫時回了一份殘缺的列表、
//! 外接硬碟沒接上卻被當成清空、時區改了讓全部檔案的修改時間差一小時……
//! 這時每個檔案單獨看都「合理」，決策表會老實地把整批進回收或重傳。
//! rclone bisync 的 `--max-delete`（預設 50%，超過就整個中止、什麼都不動）和
//! 「全部檔案都變了就中止」是同一個想法；這裡是純函式版：看這一輪的掃描結果與基準，不看動作。
//!
//! 兩種跳法，**每一側各自**檢查：
//! - 大量消失：基準裡有的檔案，這次這一側有超過 `max_vanished_pct`% 不見了。
//! - 全部都變：這一側還在的基準檔案，**每一個**都和基準不一樣（而且至少有 `min_files` 個）。
//!
//! 檔案太少（`min_files` 以下）不檢查：小資料夾刪光很正常，擋它只是添亂。
//!
//! 跳了之後整輪零動作（[`crate::sync::round::RoundPlan::Halted`]），等使用者看過、確認那是真的
//! （[`crate::sync::guard::Guard::approve_next_round`]）。
//!
//! 預設值（50%、全部、10 個）是照 rclone 的做法抄的**猜測**，待 M0 用你的真實資料夾實測再調。

use crate::model::Baseline;
use crate::sync::decision::changed;
use crate::sync::hub::{HubState, HubView};
use crate::sync::pair::PairKind;
use crate::sync::round::Snapshot;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BreakerLimits {
    /// 某一側「先前有、現在沒了」的比例**超過**這個百分比就跳（嚴格大於：剛好 50% 不跳）。
    pub max_vanished_pct: u32,
    /// 某一側還在的檔案全部都變了就跳。
    pub trip_if_all_changed: bool,
    /// 比較的基數少於這個數就不檢查。
    pub min_files: usize,
}

impl BreakerLimits {
    pub const DEFAULT: BreakerLimits = BreakerLimits {
        max_vanished_pct: 50,
        trip_if_all_changed: true,
        min_files: 10,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Local,
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripKind {
    /// 基準裡有 `prior` 個，這次有 `vanished` 個不見了。
    MassVanish { vanished: usize, prior: usize },
    /// 還在的 `present` 個基準檔案裡，`changed`（＝全部）個和基準不一樣。
    AllChanged { changed: usize, present: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trip {
    pub side: Side,
    pub kind: TripKind,
}

/// 樞紐的本機那一側，這些狀態下「本機沒有」是預期的（移出了、或已記為刪除），不算消失。
fn expected_absent(state: Option<HubState>) -> bool {
    matches!(
        state,
        Some(HubState::MovingOut | HubState::MovedOut | HubState::Deleted)
    )
}

fn check_side(
    side: Side,
    kind: PairKind,
    hub: &dyn HubView,
    baselines: &BTreeMap<String, Baseline>,
    snap: &Snapshot,
    limits: &BreakerLimits,
) -> Vec<Trip> {
    let mut prior = 0usize;
    let mut vanished = 0usize;
    let mut present = 0usize;
    let mut changed_n = 0usize;

    for (path, base) in baselines {
        // 看不出是哪一份的，既不算消失也不算有變：不當證據。
        if snap.is_ambiguous(path) {
            continue;
        }
        if side == Side::Local && kind == PairKind::Hub && expected_absent(hub.state(path)) {
            continue;
        }
        prior += 1;
        match snap.get(path) {
            None => vanished += 1,
            Some(now) => {
                present += 1;
                let mine = match side {
                    Side::Local => &base.local,
                    Side::Remote => &base.remote,
                };
                if changed(mine, now) {
                    changed_n += 1;
                }
            }
        }
    }

    let mut trips = Vec::new();
    // u128：百分比乘上檔案數不會溢位，不論門檻設多離譜。
    if prior >= limits.min_files
        && (vanished as u128) * 100 > (limits.max_vanished_pct as u128) * (prior as u128)
    {
        trips.push(Trip {
            side,
            kind: TripKind::MassVanish { vanished, prior },
        });
    }
    if limits.trip_if_all_changed
        && present > 0
        && present >= limits.min_files
        && changed_n == present
    {
        trips.push(Trip {
            side,
            kind: TripKind::AllChanged {
                changed: changed_n,
                present,
            },
        });
    }
    trips
}

/// 兩側都檢查。回傳空＝沒事。順序固定：本機先、雲端後；同一側「大量消失」在前。
pub fn check(
    kind: PairKind,
    hub: &dyn HubView,
    baselines: &BTreeMap<String, Baseline>,
    local: &Snapshot,
    remote: &Snapshot,
    limits: &BreakerLimits,
) -> Vec<Trip> {
    let mut v = check_side(Side::Local, kind, hub, baselines, local, limits);
    v.extend(check_side(
        Side::Remote,
        kind,
        hub,
        baselines,
        remote,
        limits,
    ));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Fingerprint, HashKind};
    use crate::store::Listing;
    use crate::sync::hub::{Hub, HubEntry, Journal, MemJournal};
    use crate::sync::round::ScanOutcome;

    const L: BreakerLimits = BreakerLimits::DEFAULT;

    fn fp(c: &[u8]) -> Fingerprint {
        Fingerprint::of_bytes(c, 1, &[HashKind::Md5])
    }
    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("f{i:03}")).collect()
    }
    fn base_of(paths: &[String]) -> BTreeMap<String, Baseline> {
        paths
            .iter()
            .map(|p| {
                (
                    p.clone(),
                    Baseline {
                        local: fp(p.as_bytes()),
                        remote: fp(p.as_bytes()),
                    },
                )
            })
            .collect()
    }
    /// 前 keep 個維持原樣，其餘不見。
    fn snap_keep(paths: &[String], keep: usize) -> Snapshot {
        snap_with(paths, |i, p| (i < keep).then(|| fp(p.as_bytes())))
    }
    fn snap_with(paths: &[String], f: impl Fn(usize, &String) -> Option<Fingerprint>) -> Snapshot {
        let mut l = Listing::new();
        for (i, p) in paths.iter().enumerate() {
            if let Some(x) = f(i, p) {
                l.push(p.clone(), x);
            }
        }
        match ScanOutcome::from_listing(l) {
            ScanOutcome::Complete(s) => s,
            ScanOutcome::Failed(_) => unreachable!(),
        }
    }
    fn hub() -> Hub<MemJournal> {
        Hub::new(MemJournal::new())
    }
    fn run(
        kind: PairKind,
        h: &dyn HubView,
        b: &BTreeMap<String, Baseline>,
        l: &Snapshot,
        r: &Snapshot,
        limits: &BreakerLimits,
    ) -> Vec<Trip> {
        check(kind, h, b, l, r, limits)
    }

    #[test]
    fn quiet_round_does_not_trip() {
        let p = names(20);
        let b = base_of(&p);
        let s = snap_keep(&p, 20);
        assert!(run(PairKind::Plain, &hub(), &b, &s, &s, &L).is_empty());
    }

    #[test]
    fn exactly_the_threshold_does_not_trip_one_more_does() {
        let p = names(10);
        let b = base_of(&p);
        let all = snap_keep(&p, 10);
        // 10 個消失 5 個＝50%：不跳。
        assert!(run(PairKind::Plain, &hub(), &b, &all, &snap_keep(&p, 5), &L).is_empty());
        // 消失 6 個＝60%：跳，且指的是雲端這一側。
        assert_eq!(
            run(PairKind::Plain, &hub(), &b, &all, &snap_keep(&p, 4), &L),
            vec![Trip {
                side: Side::Remote,
                kind: TripKind::MassVanish {
                    vanished: 6,
                    prior: 10
                }
            }]
        );
    }

    #[test]
    fn percentage_is_computed_exactly_not_by_integer_division() {
        // 11 個消失 6 個（留 5 個）＝54.5% → 跳；消失 5 個（留 6 個）＝45.5% → 不跳。
        let p = names(11);
        let b = base_of(&p);
        let all = snap_keep(&p, 11);
        assert_eq!(
            run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 5), &all, &L).len(),
            1
        );
        assert!(run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 6), &all, &L).is_empty());
        // 整數除法抓不到的邊界：9 個消失 3 個＝33.3%，門檻 33 → 跳（整數除法會算成 33，不大於 33）；
        // 門檻 34 → 不跳。
        let p = names(9);
        let b = base_of(&p);
        let all = snap_keep(&p, 9);
        let lim = |pct| BreakerLimits {
            max_vanished_pct: pct,
            trip_if_all_changed: false,
            min_files: 9,
        };
        assert_eq!(
            run(
                PairKind::Plain,
                &hub(),
                &b,
                &snap_keep(&p, 6),
                &all,
                &lim(33)
            )
            .len(),
            1
        );
        assert!(run(
            PairKind::Plain,
            &hub(),
            &b,
            &snap_keep(&p, 6),
            &all,
            &lim(34)
        )
        .is_empty());
    }

    #[test]
    fn small_folders_are_never_checked() {
        let p = names(9);
        let b = base_of(&p);
        let all = snap_keep(&p, 9);
        // 全部消失，但只有 9 個（< 10）。
        assert!(run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 0), &all, &L).is_empty());
        // 剛好 10 個就檢查。
        let p = names(10);
        let b = base_of(&p);
        let all = snap_keep(&p, 10);
        assert_eq!(
            run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 0), &all, &L).len(),
            1
        );
    }

    #[test]
    fn each_side_is_checked_on_its_own() {
        let p = names(20);
        let b = base_of(&p);
        let all = snap_keep(&p, 20);
        let none = snap_keep(&p, 0);
        let t = run(PairKind::Plain, &hub(), &b, &none, &all, &L);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].side, Side::Local);
        let t = run(PairKind::Plain, &hub(), &b, &none, &none, &L);
        assert_eq!(
            t.iter().map(|x| x.side).collect::<Vec<_>>(),
            vec![Side::Local, Side::Remote]
        );
    }

    #[test]
    fn everything_changed_trips_but_one_unchanged_file_does_not() {
        let p = names(10);
        let b = base_of(&p);
        let same = snap_keep(&p, 10);
        let all_new = snap_with(&p, |_, q| Some(fp(format!("{q}-新").as_bytes())));
        assert_eq!(
            run(PairKind::Plain, &hub(), &b, &all_new, &same, &L),
            vec![Trip {
                side: Side::Local,
                kind: TripKind::AllChanged {
                    changed: 10,
                    present: 10
                }
            }]
        );
        let nine_new = snap_with(&p, |i, q| {
            Some(if i == 0 {
                fp(q.as_bytes())
            } else {
                fp(format!("{q}-新").as_bytes())
            })
        });
        assert!(run(PairKind::Plain, &hub(), &b, &nine_new, &same, &L).is_empty());
    }

    #[test]
    fn all_changed_needs_enough_files_and_can_be_switched_off() {
        let p = names(9);
        let b = base_of(&p);
        let same = snap_keep(&p, 9);
        let all_new = snap_with(&p, |_, q| Some(fp(format!("{q}-新").as_bytes())));
        assert!(run(PairKind::Plain, &hub(), &b, &all_new, &same, &L).is_empty());

        let p = names(12);
        let b = base_of(&p);
        let same = snap_keep(&p, 12);
        let all_new = snap_with(&p, |_, q| Some(fp(format!("{q}-新").as_bytes())));
        let off = BreakerLimits {
            trip_if_all_changed: false,
            ..L
        };
        assert!(run(PairKind::Plain, &hub(), &b, &all_new, &same, &off).is_empty());
        assert_eq!(
            run(PairKind::Plain, &hub(), &b, &all_new, &same, &L).len(),
            1
        );
    }

    #[test]
    fn nothing_present_is_not_all_changed() {
        // 全部消失是「大量消失」，不是「全部都變」；沒有東西在的時候後者不成立（0 == 0 的陷阱）。
        let p = names(10);
        let b = base_of(&p);
        let same = snap_keep(&p, 10);
        let t = run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 0), &same, &L);
        assert_eq!(t.len(), 1);
        assert!(matches!(t[0].kind, TripKind::MassVanish { .. }));
        // 門檻設成 0 也一樣。
        let zero = BreakerLimits {
            max_vanished_pct: 100,
            trip_if_all_changed: true,
            min_files: 0,
        };
        assert!(run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 0), &same, &zero).is_empty());
    }

    #[test]
    fn a_timezone_shift_on_hashless_files_trips() {
        // 沒有雜湊、大小相同、修改時間全部差一小時：每個都「判斷不了＝當作變了」。
        // 沒有保險絲的話，這一整批會被當成全部更新而重傳。
        let p = names(10);
        let mk = |t: i64| Fingerprint::new(5, t);
        let b: BTreeMap<String, Baseline> = p
            .iter()
            .map(|x| {
                (
                    x.clone(),
                    Baseline {
                        local: mk(1_000),
                        remote: mk(1_000),
                    },
                )
            })
            .collect();
        let shifted = snap_with(&p, |_, _| Some(mk(1_000 + 3_600)));
        let same = snap_with(&p, |_, _| Some(mk(1_000)));
        let t = run(PairKind::Plain, &hub(), &b, &shifted, &same, &L);
        assert_eq!(t.len(), 1);
        assert!(matches!(t[0].kind, TripKind::AllChanged { .. }));
        // 差在容差內（2 秒）就不跳。
        let jitter = snap_with(&p, |_, _| Some(mk(1_002)));
        assert!(run(PairKind::Plain, &hub(), &b, &jitter, &same, &L).is_empty());
    }

    #[test]
    fn ambiguous_paths_are_not_evidence_either_way() {
        let p = names(20);
        let b = base_of(&p);
        let all = snap_keep(&p, 20);
        // 20 個全是同名多份：不是「消失」。
        let mut l = Listing::new();
        for x in &p {
            l.mark_ambiguous(x.clone());
        }
        let amb = match ScanOutcome::from_listing(l) {
            ScanOutcome::Complete(s) => s,
            ScanOutcome::Failed(_) => unreachable!(),
        };
        assert!(run(PairKind::Plain, &hub(), &b, &all, &amb, &L).is_empty());
    }

    #[test]
    fn hub_local_side_ignores_files_that_are_supposed_to_be_gone() {
        let p = names(20);
        let b = base_of(&p);
        let mut j = MemJournal::new();
        for (i, x) in p.iter().enumerate() {
            let state = match i % 3 {
                0 => HubState::MovedOut,
                1 => HubState::MovingOut,
                _ => HubState::Deleted,
            };
            j.put(
                x,
                HubEntry {
                    state,
                    verified: None,
                    expect: None,
                },
            )
            .unwrap();
        }
        let h = Hub::new(j);
        let gone = snap_keep(&p, 0);
        let all = snap_keep(&p, 20);
        // 樞紐這側：全部都是「該不在」→ 不跳。
        assert!(run(PairKind::Hub, &h, &b, &gone, &all, &L).is_empty());
        // 對照：一般的組沒有這個豁免，同樣的掃描會跳。
        assert_eq!(run(PairKind::Plain, &h, &b, &gone, &all, &L).len(), 1);
        // 豁免只限本機側：雲端那邊消失照跳。
        assert_eq!(run(PairKind::Hub, &h, &b, &all, &gone, &L).len(), 1);
    }

    #[test]
    fn hub_files_still_on_local_are_counted() {
        // 沒登記的樞紐路徑＝在本機：消失要算。
        let p = names(10);
        let b = base_of(&p);
        let all = snap_keep(&p, 10);
        assert_eq!(
            run(PairKind::Hub, &hub(), &b, &snap_keep(&p, 0), &all, &L).len(),
            1
        );
    }

    #[test]
    fn absurd_thresholds_do_not_overflow() {
        let p = names(10);
        let b = base_of(&p);
        let all = snap_keep(&p, 10);
        let huge = BreakerLimits {
            max_vanished_pct: u32::MAX,
            trip_if_all_changed: false,
            min_files: 0,
        };
        assert!(run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 0), &all, &huge).is_empty());
        let never = BreakerLimits {
            min_files: usize::MAX,
            ..L
        };
        assert!(run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 0), &all, &never).is_empty());
        let zero = BreakerLimits {
            max_vanished_pct: 0,
            trip_if_all_changed: false,
            min_files: 1,
        };
        // 門檻 0%：只要有一個消失就跳。
        assert_eq!(
            run(PairKind::Plain, &hub(), &b, &snap_keep(&p, 9), &all, &zero).len(),
            1
        );
        assert!(run(PairKind::Plain, &hub(), &b, &all, &all, &zero).is_empty());
    }

    #[test]
    fn empty_baseline_never_trips() {
        let none = BTreeMap::new();
        let s = snap_keep(&names(50), 50);
        assert!(run(PairKind::Plain, &hub(), &none, &s, &s, &L).is_empty());
    }
}
