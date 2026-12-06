//! 雲端消失的二次確認（§2.8）。
//!
//! 決策表看到「基準裡有、雲端這次沒看見、本機沒變」就會下結論：雲端刪了 → 本機那份進回收
//! （樞紐還會記「已刪除」，讓另一朵雲的副本也進回收）。可是「這次沒看見」不一定是「刪了」：
//! - 雲端列表有延遲：rclone 文件提醒，Google 共用雲端硬碟配合 `--fast-list` 會在大約一小時內看不到新檔；
//!   我們剛上傳完、基準剛寫好，下一輪列表卻還沒有它——照決策表走，剛傳上去的檔案就被當成「雲端刪了」。
//! - 雲端 API 偶爾回殘缺的列表、換帳號、權限暫時變動。
//!
//! 所以這個結論要**多看幾次**才算數。規則（[`ConfirmPolicy`]）：
//! 1. 連續 `rounds` 次**完整**掃描都沒看見（掃描失敗不算，也不重置；看見了就重置）；
//! 2. 第一次沒看見到現在，至少隔 `min_gap_secs`（避免事件密集時幾秒內連掃幾次就湊滿次數）；
//! 3. 這個路徑不能在我們自己剛寫過之後的 `write_grace_secs` 之內（那段時間的「沒看見」不算，連次數都不記）。
//!
//! 只管「雲端消失 → 動手」這兩種結論（本機進回收、清基準）。本機改過的那一邊不受影響——
//! 「一邊刪、一邊改 → 改的贏」是補回雲端，不破壞任何東西，不需要等。
//!
//! 預設值（2 次、10 分鐘、1 小時）是**猜測**：來自 rclone 文件提到的延遲量級，待 M0 實測各家雲端再調。
//! 帳本在記憶體裡；正式版要隨基準一起存進資料庫。重開機只會讓計數歸零（多等一陣子），不會多做事。

use crate::model::Baseline;
use crate::sync::round::Snapshot;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfirmPolicy {
    /// 連續幾次完整掃描都沒看見才算數。1＝不二次確認。
    pub rounds: u32,
    /// 第一次沒看見到現在至少隔幾秒。
    pub min_gap_secs: i64,
    /// 我們自己寫過這個路徑之後，幾秒內「沒看見」不算數。
    pub write_grace_secs: i64,
}

impl ConfirmPolicy {
    pub const DEFAULT: ConfirmPolicy = ConfirmPolicy {
        rounds: 2,
        min_gap_secs: 600,
        write_grace_secs: 3_600,
    };
    /// 看一次就算數（沒有二次確認）。底層測試與舊行為用。
    pub const IMMEDIATE: ConfirmPolicy = ConfirmPolicy {
        rounds: 1,
        min_gap_secs: 0,
        write_grace_secs: 0,
    };
}

/// 某個路徑「連續沒看見」的紀錄。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Absence {
    /// 第一次沒看見的時間。
    pub since: i64,
    /// 到現在連續幾次完整掃描都沒看見。
    pub rounds: u32,
}

/// 過去 `secs` 秒之內（時鐘倒退或差值算不出來，一律算「還在裡面」——寧可多等）。
fn within(since: i64, now: i64, secs: i64) -> bool {
    match now.checked_sub(since) {
        Some(d) => d < secs,
        None => true,
    }
}

/// 至少過了 `secs` 秒（時鐘倒退或差值算不出來，算「還沒到」）。
fn at_least(since: i64, now: i64, secs: i64) -> bool {
    match now.checked_sub(since) {
        Some(d) => d >= secs,
        None => false,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AbsenceLedger {
    absent: BTreeMap<String, Absence>,
    wrote: BTreeMap<String, i64>,
}

impl AbsenceLedger {
    pub fn new() -> AbsenceLedger {
        AbsenceLedger::default()
    }

    /// 一次**完整**掃描之後呼叫一次：對基準裡的每個路徑，記下雲端這次有沒有看見。
    /// 看見（包括同名多份——它是「在，只是看不出哪一份」）→ 重置；沒看見 → 次數加一；
    /// 剛寫過的路徑沒看見 → 不算（也不記）。
    pub fn observe(
        &mut self,
        baselines: &BTreeMap<String, Baseline>,
        remote: &Snapshot,
        now: i64,
        policy: &ConfirmPolicy,
    ) {
        self.absent.retain(|p, _| baselines.contains_key(p));
        self.wrote
            .retain(|_, &mut t| within(t, now, policy.write_grace_secs));

        for p in baselines.keys() {
            if remote.is_seen(p) || self.wrote.contains_key(p) {
                self.absent.remove(p);
                continue;
            }
            let e = self.absent.entry(p.clone()).or_insert(Absence {
                since: now,
                rounds: 0,
            });
            e.rounds = e.rounds.saturating_add(1);
        }
    }

    /// 我們剛在雲端寫了這個路徑（上傳、覆寫、恢復…）。在寬限期內它的「沒看見」不算數。
    /// 執行方在每一次成功寫入雲端的當下呼叫（崩潰復原時補上的寫入也要）。
    pub fn wrote(&mut self, path: &str, at: i64) {
        self.absent.remove(path);
        let e = self.wrote.entry(path.to_string()).or_insert(at);
        if at > *e {
            *e = at;
        }
    }

    /// 這個路徑「雲端消失」的結論，現在可以動手了嗎？
    pub fn confirmed(&self, path: &str, now: i64, policy: &ConfirmPolicy) -> bool {
        if let Some(&t) = self.wrote.get(path) {
            if within(t, now, policy.write_grace_secs) {
                return false;
            }
        }
        match self.absent.get(path) {
            None => false,
            Some(a) => a.rounds >= policy.rounds && at_least(a.since, now, policy.min_gap_secs),
        }
    }

    pub fn absence(&self, path: &str) -> Option<Absence> {
        self.absent.get(path).copied()
    }
    pub fn last_write(&self, path: &str) -> Option<i64> {
        self.wrote.get(path).copied()
    }
    pub fn absent_paths(&self) -> impl Iterator<Item = &str> {
        self.absent.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Fingerprint;
    use crate::store::Listing;
    use crate::sync::round::ScanOutcome;

    const P: ConfirmPolicy = ConfirmPolicy::DEFAULT;

    fn fp() -> Fingerprint {
        Fingerprint::new(1, 1)
    }
    fn base(paths: &[&str]) -> BTreeMap<String, Baseline> {
        paths
            .iter()
            .map(|p| {
                (
                    p.to_string(),
                    Baseline {
                        local: fp(),
                        remote: fp(),
                    },
                )
            })
            .collect()
    }
    fn snap(present: &[&str], ambiguous: &[&str]) -> Snapshot {
        let mut l = Listing::new();
        for p in present {
            l.push(*p, fp());
        }
        for p in ambiguous {
            l.mark_ambiguous(*p);
        }
        match ScanOutcome::from_listing(l) {
            ScanOutcome::Complete(s) => s,
            ScanOutcome::Failed(_) => unreachable!(),
        }
    }

    #[test]
    fn one_sighting_of_absence_is_not_enough_by_default() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 1_000, &P);
        assert_eq!(
            g.absence("a"),
            Some(Absence {
                since: 1_000,
                rounds: 1
            })
        );
        assert!(!g.confirmed("a", 1_000, &P));
        assert!(!g.confirmed("a", 100_000, &P), "次數不夠，等再久也不算");
    }

    #[test]
    fn two_sightings_far_enough_apart_confirm() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 1_000, &P);
        g.observe(&b, &snap(&[], &[]), 1_600, &P);
        assert_eq!(g.absence("a").unwrap().rounds, 2);
        assert!(g.confirmed("a", 1_600, &P), "剛好隔 600 秒（含）算數");
    }

    #[test]
    fn two_sightings_too_close_do_not_confirm() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 1_000, &P);
        g.observe(&b, &snap(&[], &[]), 1_599, &P);
        assert!(!g.confirmed("a", 1_599, &P));
        // 時間到了就算（次數已經夠）。
        assert!(g.confirmed("a", 1_600, &P));
    }

    #[test]
    fn reappearing_resets_the_count() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 1_000, &P);
        g.observe(&b, &snap(&["a"], &[]), 1_700, &P); // 又看見了
        assert_eq!(g.absence("a"), None);
        g.observe(&b, &snap(&[], &[]), 2_400, &P);
        assert_eq!(
            g.absence("a"),
            Some(Absence {
                since: 2_400,
                rounds: 1
            }),
            "要從頭算，不能沿用 1_000 那次"
        );
        assert!(!g.confirmed("a", 2_400, &P));
    }

    #[test]
    fn an_ambiguous_sighting_counts_as_seen() {
        // 同名多份是「在，只是看不出哪一份」，不是消失。
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 1_000, &P);
        g.observe(&b, &snap(&[], &["a"]), 1_700, &P);
        assert_eq!(g.absence("a"), None);
    }

    #[test]
    fn paths_without_baseline_are_not_tracked_and_dropped_baselines_are_forgotten() {
        let mut g = AbsenceLedger::new();
        g.observe(&base(&["a"]), &snap(&[], &[]), 1_000, &P);
        assert!(g.absence("a").is_some());
        g.observe(&base(&["z"]), &snap(&[], &[]), 1_100, &P);
        assert_eq!(g.absence("a"), None, "基準已經沒有它，帳本不留");
        assert!(g.absence("z").is_some());
        assert_eq!(g.absent_paths().collect::<Vec<_>>(), vec!["z"]);
    }

    #[test]
    fn absence_right_after_our_own_write_is_ignored() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.wrote("a", 1_000);
        // 寬限期（3600 秒）內：不記、不算。
        g.observe(&b, &snap(&[], &[]), 1_100, &P);
        g.observe(&b, &snap(&[], &[]), 2_000, &P);
        g.observe(&b, &snap(&[], &[]), 4_599, &P);
        assert_eq!(g.absence("a"), None);
        assert!(!g.confirmed("a", 4_599, &P));
        // 寬限期過了，從頭算兩次、隔 10 分鐘。
        g.observe(&b, &snap(&[], &[]), 4_600, &P);
        assert_eq!(g.absence("a").unwrap().rounds, 1);
        assert!(!g.confirmed("a", 4_600, &P));
        g.observe(&b, &snap(&[], &[]), 5_200, &P);
        assert!(g.confirmed("a", 5_200, &P));
        assert_eq!(g.last_write("a"), None, "過期的寫入紀錄會被清掉");
    }

    #[test]
    fn writing_clears_an_existing_absence_streak() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 1_000, &P);
        g.observe(&b, &snap(&[], &[]), 1_700, &P);
        assert!(g.confirmed("a", 1_700, &P));
        g.wrote("a", 1_800); // 我們又把它寫上去了
        assert!(!g.confirmed("a", 1_800, &P), "寫入之後先前的連續紀錄作廢");
        assert_eq!(g.absence("a"), None);
    }

    #[test]
    fn confirmed_rechecks_the_grace_even_without_a_new_observation() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 1_000, &P);
        g.observe(&b, &snap(&[], &[]), 1_700, &P);
        // 在兩次觀察之後、決策之前才寫入（執行方補記）：此刻不能動手。
        g.wrote("a", 1_700);
        assert!(!g.confirmed("a", 1_700, &P));
    }

    #[test]
    fn the_latest_write_time_wins_regardless_of_call_order() {
        let mut g = AbsenceLedger::new();
        g.wrote("a", 5_000);
        g.wrote("a", 4_000);
        assert_eq!(g.last_write("a"), Some(5_000));
        g.wrote("a", 6_000);
        assert_eq!(g.last_write("a"), Some(6_000));
    }

    #[test]
    fn immediate_policy_confirms_on_the_first_sighting() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        let im = ConfirmPolicy::IMMEDIATE;
        g.observe(&b, &snap(&[], &[]), 1_000, &im);
        assert!(g.confirmed("a", 1_000, &im));
        // 不曾沒看見的路徑永遠不算。
        assert!(!g.confirmed("never-seen-missing", 1_000, &im));
    }

    #[test]
    fn clock_going_backwards_never_confirms_early() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), 10_000, &P);
        g.observe(&b, &snap(&[], &[]), 9_000, &P); // 時鐘倒退
        assert!(!g.confirmed("a", 9_000, &P));
        // 差值溢位也一樣保守。
        let mut g = AbsenceLedger::new();
        g.observe(&b, &snap(&[], &[]), i64::MAX, &P);
        g.observe(&b, &snap(&[], &[]), i64::MIN, &P);
        assert!(!g.confirmed("a", i64::MIN, &P));
        // 倒退之後寫入寬限期也算「還在裡面」。
        let mut g = AbsenceLedger::new();
        g.wrote("a", 10_000);
        assert!(!g.confirmed("a", 5_000, &P));
        g.observe(&b, &snap(&[], &[]), 5_000, &P);
        assert_eq!(g.absence("a"), None);
    }

    #[test]
    fn confirmed_checks_the_write_grace_itself_even_if_the_restored_state_is_inconsistent() {
        // 從資料庫還原的帳本可能前後不一致（例如「剛寫過」存進去了，清掉「消失紀錄」那一步沒存到）。
        // `confirmed` 不能靠「寫入時一定清過消失紀錄」這個假設。
        let mut g = AbsenceLedger::new();
        g.absent.insert(
            "a".into(),
            Absence {
                since: 0,
                rounds: 5,
            },
        );
        g.wrote.insert("a".into(), 9_500);
        assert!(
            !g.confirmed("a", 10_000, &P),
            "剛寫過 500 秒，寬限期內不算數"
        );
        assert!(!g.confirmed("a", 9_500 + 3_599, &P));
        assert!(g.confirmed("a", 9_500 + 3_600, &P), "寬限期剛好結束");
    }

    #[test]
    fn an_older_write_never_moves_the_last_write_time_backwards() {
        let mut g = AbsenceLedger::new();
        g.wrote("a", 5_000);
        g.wrote("a", 3_000);
        assert_eq!(g.last_write("a"), Some(5_000));
        g.wrote("a", 7_000);
        assert_eq!(g.last_write("a"), Some(7_000));
    }

    #[test]
    fn the_grace_check_is_conservative_when_the_time_difference_overflows() {
        let mut g = AbsenceLedger::new();
        // 其餘條件都滿足（次數夠、隔夠久），只差寬限期：差值 -2 - i64::MAX 溢位，要當成「還在寬限期內」。
        g.absent.insert(
            "a".into(),
            Absence {
                since: -1_002,
                rounds: 5,
            },
        );
        g.wrote.insert("a".into(), i64::MAX);
        assert!(!g.confirmed("a", -2, &P));
        // 對照：沒有寫入紀錄時，同樣的帳本是確認的。
        g.wrote.clear();
        assert!(g.confirmed("a", -2, &P));
    }

    #[test]
    fn counts_saturate_instead_of_overflowing() {
        let b = base(&["a"]);
        let mut g = AbsenceLedger::new();
        g.absent.insert(
            "a".into(),
            Absence {
                since: 0,
                rounds: u32::MAX,
            },
        );
        g.observe(&b, &snap(&[], &[]), 10, &P);
        assert_eq!(g.absence("a").unwrap().rounds, u32::MAX);
    }
}
