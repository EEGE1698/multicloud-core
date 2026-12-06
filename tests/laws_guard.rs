//! 三道保險的定律：每一項都另外寫一份獨立的「規格版」答案來對照（暴力、逐對、逐步，不共用實作的結構），
//! 再丟大量隨機輸入。和 `guards`（指定情境）、`sync_random`（隨機世界）不同的角度。

mod common;

use common::rng::Rng;
use std::collections::{BTreeMap, BTreeSet};
use sync_core::model::{Baseline, Fingerprint, HashKind};
use sync_core::names::{check_local_name, clashes, BadName};
use sync_core::store::Listing;
use sync_core::sync::breaker::{self, BreakerLimits, Side, Trip, TripKind};
use sync_core::sync::confirm::{AbsenceLedger, ConfirmPolicy};
use sync_core::sync::decision::{Action, Problem};
use sync_core::sync::guard::{Guard, GuardConfig};
use sync_core::sync::hub::{Hub, HubEntry, HubState, HubView, Journal, MemJournal};
use sync_core::sync::pair::{decide_pair, HubEffect, PairDecision, PairKind};
use sync_core::sync::round::{
    plan_round, plan_round_with, PlanConfig, Planned, RoundPlan, ScanOutcome,
};

// ---------------------------------------------------------------------
// 名稱碰撞
// ---------------------------------------------------------------------

/// 測試字母表的「標準名」：手寫的對照表，不經過 `fold`。
/// 同一個標準名＝在不分大小寫的檔案系統上是同一個名字。
fn canon(c: &str) -> &'static str {
    match c {
        "a" | "A" => "a",
        "b" | "B" => "b",
        "c" => "c",
        "straße" | "STRASSE" | "strasse" => "s",
        "σ" | "ς" | "Σ" => "g",
        // 開爾文符號（U+212A）小寫化後是 k。NTFS 其實分得開，但我們寧可多擋（見 names::fold 的說明）。
        "k" | "K" | "\u{212a}" => "k",
        other => panic!("測試字母表裡沒有 {other}"),
    }
}
const ALPHABET: [&str; 15] = [
    "a", "A", "b", "B", "c", "straße", "STRASSE", "σ", "ς", "Σ", "strasse", "c", "k", "K",
    "\u{212a}",
];

fn rand_path(r: &mut Rng) -> String {
    let depth = r.range(1, 3) as usize;
    (0..depth)
        .map(|_| *r.pick(&ALPHABET))
        .collect::<Vec<_>>()
        .join("/")
}

/// 規格版：逐對、逐層比。兩條路徑在第 i 層的「前綴」標準名相同，且
/// ① 寫法不同，或 ② 一個把它當檔案（最後一層）、另一個把它當資料夾（中間層）→ 擠在一起。
fn spec_clashes(paths: &[String]) -> BTreeSet<String> {
    let comps: Vec<Vec<&str>> = paths.iter().map(|p| p.split('/').collect()).collect();
    let mut out = BTreeSet::new();
    for (pi, p) in comps.iter().enumerate() {
        for (qi, q) in comps.iter().enumerate() {
            for i in 0..p.len() {
                for j in 0..q.len() {
                    if i != j {
                        continue; // 標準名相同的前綴一定層數相同
                    }
                    let same_canon = (0..=i).all(|k| canon(p[k]) == canon(q[k]));
                    if !same_canon {
                        continue;
                    }
                    let same_spelling = p[..=i] == q[..=j];
                    let p_is_file = i == p.len() - 1;
                    let q_is_file = j == q.len() - 1;
                    let kind_conflict = p_is_file != q_is_file;
                    if (!same_spelling || kind_conflict) && !(pi == qi && same_spelling) {
                        out.insert(paths[pi].clone());
                    }
                }
            }
        }
    }
    out
}

#[test]
fn clashes_match_the_brute_force_spec() {
    let mut r = Rng::new(11);
    let mut flagged = 0usize;
    let mut total = 0usize;
    for _ in 0..4_000 {
        let n = r.range(0, 7) as usize;
        let paths: Vec<String> = (0..n).map(|_| rand_path(&mut r)).collect();
        let got = clashes(paths.iter().map(String::as_str));
        let want = spec_clashes(&paths);
        assert_eq!(got, want, "輸入 {paths:?}");
        flagged += got.len();
        total += n;
    }
    // 兩種結果都要真的出現過，否則是空轉。
    assert!(
        flagged > 1_000 && total - flagged > 1_000,
        "{flagged}/{total}"
    );
}

#[test]
fn clashes_ignore_order_and_only_shrink_when_paths_are_removed() {
    let mut r = Rng::new(12);
    for _ in 0..2_000 {
        let n = r.range(1, 8) as usize;
        let paths: Vec<String> = (0..n).map(|_| rand_path(&mut r)).collect();
        let all = clashes(paths.iter().map(String::as_str));
        let mut rev = paths.clone();
        rev.reverse();
        assert_eq!(all, clashes(rev.iter().map(String::as_str)));
        // 拿掉一個，剩下的碰撞只可能變少。
        let drop = r.below(n as u64) as usize;
        let rest: Vec<&str> = paths
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != drop)
            .map(|(_, p)| p.as_str())
            .collect();
        let sub = clashes(rest.iter().copied());
        assert!(sub.is_subset(&all), "{paths:?} 拿掉 {drop}");
        // 回傳的一定是輸入裡的路徑。
        assert!(all.iter().all(|p| paths.contains(p)));
    }
}

// ---------------------------------------------------------------------
// Windows 檔名
// ---------------------------------------------------------------------

const RESERVED: [&str; 28] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "COM¹", "COM²", "COM³", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8",
    "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// 規格版：照 Microsoft 文件逐條列出，最後才算長度。
fn spec_ok(path: &str, root: usize) -> bool {
    let utf16 = |s: &str| s.encode_utf16().count();
    for c in path.split('/') {
        if c.is_empty() || c == "." || c == ".." {
            return false;
        }
        if c.chars().any(|ch| {
            (ch as u32) <= 31 || ['<', '>', ':', '"', '/', '\\', '|', '?', '*'].contains(&ch)
        }) {
            return false;
        }
        if c.ends_with(' ') || c.ends_with('.') {
            return false;
        }
        // 保留名：副檔名前的部分（結尾空白不算），不分大小寫。
        let stem = c.split('.').next().unwrap();
        let stem = stem.trim_end_matches(' ').to_uppercase();
        if RESERVED.contains(&stem.as_str()) {
            return false;
        }
        if utf16(c) > 255 {
            return false;
        }
    }
    let last = path.rsplit('/').next().unwrap();
    let staging = 28;
    let effective = utf16(path) - utf16(last) + utf16(last).max(staging);
    root as u128 + 1 + effective as u128 <= 259
}

fn rand_name_char(r: &mut Rng) -> char {
    *r.pick(&[
        'a', 'b', 'Z', '0', '9', '.', '.', ' ', '-', '_', '/', '/', '\\', ':', '*', '?', '"', '<',
        '>', '|', '\u{1}', '\u{1f}', '\u{7f}', 'é', '報', '😀', '¹',
    ])
}

fn rand_name(r: &mut Rng) -> String {
    match r.below(6) {
        0 => {
            // 以保留名為主角，再加料。
            let base = *r.pick(&[
                "con", "NUL", "Com1", "lpt9", "Aux", "COM¹", "prn", "com10", "CONX", "com0",
                "LPT0", "lpt³", "Com²", "COM9", "lpt1", "CON1", "COM",
            ]);
            let tail = *r.pick(&["", "", ".txt", " .txt", ".", " ", ".tar.gz", "/x", "x/"]);
            format!("{base}{tail}")
        }
        1 => {
            // 很長的名稱（碰長度邊界）。
            let n = r.range(240, 270) as usize;
            let c = *r.pick(&['a', '😀']);
            let mut s: String = std::iter::repeat_n(c, n / if c == 'a' { 1 } else { 2 }).collect();
            if r.chance(1, 3) {
                s.push_str("/f");
            }
            s
        }
        _ => {
            let n = r.range(0, 8) as usize;
            (0..n).map(|_| rand_name_char(r)).collect()
        }
    }
}

#[test]
fn check_local_name_matches_the_spec_and_never_panics() {
    let mut r = Rng::new(13);
    let mut oks = 0u32;
    let mut errs = 0u32;
    for _ in 0..20_000 {
        let name = rand_name(&mut r);
        let root = *r.pick(&[
            0usize,
            3,
            7,
            40,
            200,
            229,
            230,
            231,
            232,
            240,
            257,
            258,
            259,
            260,
            1_000,
            usize::MAX,
        ]);
        let got = check_local_name(&name, root);
        assert_eq!(got.is_ok(), spec_ok(&name, root), "{name:?} root={root}");
        if got.is_ok() {
            oks += 1;
        } else {
            errs += 1;
        }
    }
    assert!(oks > 800 && errs > 800, "{oks}/{errs}");
}

#[test]
fn a_longer_root_never_makes_a_name_acceptable() {
    let mut r = Rng::new(14);
    for _ in 0..3_000 {
        let name = rand_name(&mut r);
        let mut was_err = false;
        for root in [0usize, 5, 50, 150, 250, 259, 300] {
            let res = check_local_name(&name, root);
            if was_err {
                assert!(res.is_err(), "{name:?} root={root}");
            }
            was_err |= res.is_err();
        }
    }
}

#[test]
fn a_dot_dot_component_is_never_accepted_wherever_it_sits() {
    let mut r = Rng::new(15);
    for _ in 0..2_000 {
        let pre = if r.chance(1, 2) { "ok/" } else { "" };
        let post = if r.chance(1, 2) { "/ok" } else { "" };
        let p = format!("{pre}..{post}");
        assert_eq!(check_local_name(&p, 0), Err(BadName::DotComponent), "{p}");
    }
}

// ---------------------------------------------------------------------
// 二次確認的帳本
// ---------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Ev {
    Seen,
    /// 雲端這一輪看得到這個路徑，但同名多份：算「看見」（它在，只是看不出哪一份）。
    Ambig,
    Missing,
    Wrote,
}

/// 規格版：一步一步照文件的三條規則推演（時間單調不減）。
struct SpecLedger {
    first: Option<i64>,
    rounds: u32,
    last_write: Option<i64>,
}

impl SpecLedger {
    fn in_grace(&self, now: i64, grace: i64) -> bool {
        self.last_write.is_some_and(|w| now - w < grace)
    }
    fn step(&mut self, ev: Ev, now: i64, p: &ConfirmPolicy) {
        match ev {
            Ev::Seen | Ev::Ambig => {
                self.first = None;
                self.rounds = 0;
            }
            Ev::Wrote => {
                self.last_write = Some(self.last_write.map_or(now, |w| w.max(now)));
                self.first = None;
                self.rounds = 0;
            }
            Ev::Missing => {
                if self.in_grace(now, p.write_grace_secs) {
                    self.first = None;
                    self.rounds = 0;
                } else {
                    self.first.get_or_insert(now);
                    self.rounds += 1;
                }
            }
        }
    }
    fn confirmed(&self, now: i64, p: &ConfirmPolicy) -> bool {
        !self.in_grace(now, p.write_grace_secs)
            && self.rounds >= p.rounds
            && self.first.is_some_and(|f| now - f >= p.min_gap_secs)
    }
}

fn snapshot_with(paths: &[&str], ambiguous: &[&str]) -> sync_core::sync::round::Snapshot {
    let mut l = Listing::new();
    for p in paths {
        l.push(*p, Fingerprint::new(1, 1));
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
fn the_ledger_matches_a_step_by_step_spec_over_random_histories() {
    let mut r = Rng::new(16);
    let mut confirmed_true = 0u32;
    let mut confirmed_false = 0u32;
    for _ in 0..3_000 {
        let policy = ConfirmPolicy {
            rounds: *r.pick(&[1u32, 2, 3]),
            min_gap_secs: *r.pick(&[0i64, 60, 600]),
            write_grace_secs: *r.pick(&[0i64, 100, 3_600]),
        };
        let mut ledger = AbsenceLedger::new();
        let mut spec = SpecLedger {
            first: None,
            rounds: 0,
            last_write: None,
        };
        // 基準裡有 p，還有一個陪襯的 q（一直都在）。
        let base: BTreeMap<String, Baseline> = ["p", "q"]
            .iter()
            .map(|k| {
                (
                    k.to_string(),
                    Baseline {
                        local: Fingerprint::new(1, 1),
                        remote: Fingerprint::new(1, 1),
                    },
                )
            })
            .collect();
        let mut now = 1_000i64;
        for _ in 0..r.range(1, 25) {
            now += *r.pick(&[
                0i64, 1, 59, 60, 300, 599, 600, 601, 1_800, 3_599, 3_600, 10_000,
            ]);
            let ev = match r.below(12) {
                0..=4 => Ev::Missing,
                5..=7 => Ev::Seen,
                8 => Ev::Ambig,
                _ => Ev::Wrote,
            };
            match ev {
                Ev::Wrote => ledger.wrote("p", now),
                Ev::Seen => ledger.observe(&base, &snapshot_with(&["p", "q"], &[]), now, &policy),
                Ev::Ambig => ledger.observe(&base, &snapshot_with(&["q"], &["p"]), now, &policy),
                Ev::Missing => ledger.observe(&base, &snapshot_with(&["q"], &[]), now, &policy),
            }
            spec.step(ev, now, &policy);
            // 隨機挑一個「現在」來問（不早於最後一次事件）。
            let ask = now + *r.pick(&[0i64, 0, 1, 599, 600, 3_600]);
            let want = spec.confirmed(ask, &policy);
            assert_eq!(
                ledger.confirmed("p", ask, &policy),
                want,
                "政策 {policy:?} 事件 {ev:?}@{now} 問 {ask}\\n規格 first={:?} rounds={} write={:?}\\n帳本 {:?}",
                spec.first,
                spec.rounds,
                spec.last_write,
                ledger
            );
            // 陪襯的 q 一直看得見，永遠不該被確認。
            assert!(!ledger.confirmed("q", ask, &policy));
            if want {
                confirmed_true += 1;
            } else {
                confirmed_false += 1;
            }
        }
    }
    assert!(
        confirmed_true > 500 && confirmed_false > 500,
        "{confirmed_true}/{confirmed_false}"
    );
}

// ---------------------------------------------------------------------
// 大量變動保險絲
// ---------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum St {
    Same,
    Changed,
    Gone,
    Ambiguous,
}

fn fp(tag: u8) -> Fingerprint {
    Fingerprint::of_bytes(&[tag], 1, &[HashKind::Md5])
}

#[test]
fn the_breaker_matches_a_counting_spec_on_both_sides_and_both_kinds() {
    let mut r = Rng::new(17);
    let mut trips_seen = 0u32;
    let mut quiet_seen = 0u32;
    for _ in 0..4_000 {
        let n = r.range(0, 30) as usize;
        let names: Vec<String> = (0..n).map(|i| format!("f{i:02}")).collect();
        let base: BTreeMap<String, Baseline> = names
            .iter()
            .map(|p| {
                (
                    p.clone(),
                    // 兩側的基準刻意不同：看錯側的基準就會被抓到。
                    Baseline {
                        local: fp(1),
                        remote: fp(3),
                    },
                )
            })
            .collect();
        // 兩側各自一個隨機狀態；偏向「全部一樣」或「大半消失」，才碰得到門檻。
        let bias = r.below(4);
        let pick = |r: &mut Rng| match (bias, r.below(10)) {
            (0, _) => St::Same,
            (1, 0..=7) => St::Gone,
            (2, 0..=8) => St::Changed,
            (_, 0..=3) => St::Same,
            (_, 4..=5) => St::Changed,
            (_, 6..=7) => St::Gone,
            _ => St::Ambiguous,
        };
        let ls: Vec<St> = names.iter().map(|_| pick(&mut r)).collect();
        let rs: Vec<St> = names.iter().map(|_| pick(&mut r)).collect();
        let build = |states: &[St], same: u8, changed: u8| {
            let mut l = Listing::new();
            for (p, s) in names.iter().zip(states) {
                match s {
                    St::Same => l.push(p.clone(), fp(same)),
                    St::Changed => l.push(p.clone(), fp(changed)),
                    St::Gone => {}
                    St::Ambiguous => l.mark_ambiguous(p.clone()),
                }
            }
            match ScanOutcome::from_listing(l) {
                ScanOutcome::Complete(s) => s,
                ScanOutcome::Failed(_) => unreachable!(),
            }
        };
        let (lsnap, rsnap) = (build(&ls, 1, 2), build(&rs, 3, 4));
        let limits = BreakerLimits {
            max_vanished_pct: *r.pick(&[0u32, 25, 50, 75, 100]),
            trip_if_all_changed: r.chance(2, 3),
            min_files: *r.pick(&[0usize, 1, 5, 10]),
        };
        // 樞紐：本機側有些路徑「該不在」。
        let kind = if r.chance(1, 2) {
            PairKind::Hub
        } else {
            PairKind::Plain
        };
        let mut j = MemJournal::new();
        // 紀錄不論哪一種組都放：一般組時樞紐的紀錄與保險絲無關，放著才擋得住「忘了分組」。
        let mut expected_absent: BTreeSet<&str> = BTreeSet::new();
        for p in &names {
            if r.chance(1, 4) {
                let state = *r.pick(&[HubState::MovedOut, HubState::MovingOut, HubState::Deleted]);
                j.put(
                    p,
                    HubEntry {
                        state,
                        verified: None,
                        expect: None,
                    },
                )
                .unwrap();
                expected_absent.insert(p.as_str());
            } else if r.chance(1, 4) {
                j.put(
                    p,
                    HubEntry {
                        state: HubState::OnLocal,
                        verified: None,
                        expect: None,
                    },
                )
                .unwrap();
            }
        }
        let hub = Hub::new(j);
        let got = breaker::check(kind, &hub, &base, &lsnap, &rsnap, &limits);

        // 規格版：逐側數數。
        let mut want: Vec<Trip> = Vec::new();
        for (side, states) in [(Side::Local, &ls), (Side::Remote, &rs)] {
            let rows: Vec<(&str, St)> = names
                .iter()
                .map(String::as_str)
                .zip(states.iter().copied())
                .filter(|(p, s)| {
                    !matches!(s, St::Ambiguous)
                        && !(side == Side::Local
                            && kind == PairKind::Hub
                            && expected_absent.contains(p))
                })
                .collect();
            let prior = rows.len();
            let vanished = rows.iter().filter(|(_, s)| matches!(s, St::Gone)).count();
            let present = rows
                .iter()
                .filter(|(_, s)| matches!(s, St::Same | St::Changed))
                .count();
            let changed = rows
                .iter()
                .filter(|(_, s)| matches!(s, St::Changed))
                .count();
            if prior >= limits.min_files
                && vanished * 100 > limits.max_vanished_pct as usize * prior
            {
                want.push(Trip {
                    side,
                    kind: TripKind::MassVanish { vanished, prior },
                });
            }
            if limits.trip_if_all_changed
                && present > 0
                && present >= limits.min_files
                && changed == present
            {
                want.push(Trip {
                    side,
                    kind: TripKind::AllChanged { changed, present },
                });
            }
        }
        assert_eq!(
            got, want,
            "kind={kind:?} limits={limits:?}\nL={ls:?}\nR={rs:?}"
        );
        if want.is_empty() {
            quiet_seen += 1;
        } else {
            trips_seen += 1;
        }
    }
    assert!(
        trips_seen > 500 && quiet_seen > 500,
        "{trips_seen}/{quiet_seen}"
    );
}

#[test]
fn raising_a_threshold_never_adds_trips() {
    let mut r = Rng::new(18);
    for _ in 0..2_000 {
        let n = r.range(0, 25) as usize;
        let names: Vec<String> = (0..n).map(|i| format!("f{i:02}")).collect();
        let base: BTreeMap<String, Baseline> = names
            .iter()
            .map(|p| {
                (
                    p.clone(),
                    Baseline {
                        local: fp(1),
                        remote: fp(1),
                    },
                )
            })
            .collect();
        let keep = r.range(0, n as i64) as usize;
        let tag = *r.pick(&[1u8, 2]);
        let build = |keep: usize, tag: u8| {
            let mut l = Listing::new();
            for p in names.iter().take(keep) {
                l.push(p.clone(), fp(tag));
            }
            match ScanOutcome::from_listing(l) {
                ScanOutcome::Complete(s) => s,
                ScanOutcome::Failed(_) => unreachable!(),
            }
        };
        let (l, rm) = (build(n, 1), build(keep, tag));
        let hub = Hub::new(MemJournal::new());
        let loose = BreakerLimits {
            max_vanished_pct: 80,
            trip_if_all_changed: true,
            min_files: 12,
        };
        let tight = BreakerLimits {
            max_vanished_pct: 30,
            trip_if_all_changed: true,
            min_files: 3,
        };
        let a = breaker::check(PairKind::Plain, &hub, &base, &l, &rm, &loose);
        let b = breaker::check(PairKind::Plain, &hub, &base, &l, &rm, &tight);
        assert!(
            a.iter().all(|t| b.contains(t)),
            "寬鬆跳了、嚴格卻沒跳 {a:?} {b:?}"
        );
    }
}

// ---------------------------------------------------------------------
// 規劃與守門員
// ---------------------------------------------------------------------

fn rand_scan(r: &mut Rng, paths: &[String]) -> ScanOutcome {
    let mut l = Listing::new();
    for p in paths {
        match r.below(8) {
            0..=2 => l.push(p.clone(), fp(1)),
            3 => l.push(p.clone(), fp(2)),
            4 => {
                l.push(p.clone(), fp(1));
                l.push(p.clone(), fp(2)); // 同名多份
            }
            _ => {} // 不在
        }
    }
    ScanOutcome::from_listing(l)
}

#[test]
fn planning_matches_a_per_path_spec_built_from_decide_pair() {
    let mut r = Rng::new(19);
    let (mut collisions, mut ambiguous_hits, mut bad_names, mut passthrough) =
        (0u32, 0u32, 0u32, 0u32);
    for _ in 0..3_000 {
        // 路徑池：字母表路徑（會有大小寫碰撞）加幾個壞名字。
        let mut pool: Vec<String> = (0..r.range(1, 8)).map(|_| rand_path(&mut r)).collect();
        pool.extend([
            "x/NUL.txt".to_string(),
            "ok".to_string(),
            "bad./f".to_string(),
        ]);
        pool.sort();
        pool.dedup();
        let base: BTreeMap<String, Baseline> = pool
            .iter()
            .filter(|_| r.chance(1, 2))
            .map(|p| {
                (
                    p.clone(),
                    Baseline {
                        local: fp(1),
                        remote: fp(1),
                    },
                )
            })
            .collect();
        let (ls, rs) = (rand_scan(&mut r, &pool), rand_scan(&mut r, &pool));
        let hub = Hub::new(MemJournal::new());
        let RoundPlan::Planned(items) = plan_round(PairKind::Plain, &hub, &base, &ls, &rs) else {
            panic!("不該中止")
        };

        let (lsn, rsn) = match (&ls, &rs) {
            (ScanOutcome::Complete(a), ScanOutcome::Complete(b)) => (a, b),
            _ => unreachable!(),
        };
        let seen: Vec<String> = pool
            .iter()
            .filter(|p| lsn.is_seen(p) || rsn.is_seen(p))
            .cloned()
            .collect();
        let clash = spec_clashes_general(&seen);

        // 規格：逐路徑推出「應該有的項目」，整份和規劃結果比對（含順序以外的所有欄位）。
        let mut want: Vec<Planned> = Vec::new();
        for p in &pool {
            let ambiguous = lsn.is_ambiguous(p) || rsn.is_ambiguous(p);
            let decision = if ambiguous || clash.contains(p.as_str()) {
                collisions += 1;
                ambiguous_hits += ambiguous as u32;
                PairDecision {
                    action: Action::Problem(Problem::NameCollision),
                    effect: HubEffect::None,
                }
            } else {
                let d0 = decide_pair(
                    PairKind::Plain,
                    &hub,
                    p,
                    base.get(p),
                    lsn.get(p),
                    rsn.get(p),
                );
                match check_local_name(p, 0) {
                    Err(bad) if spec_writes_local(&d0.action) => {
                        bad_names += 1;
                        PairDecision {
                            action: Action::Problem(Problem::BadLocalName(bad)),
                            effect: HubEffect::None,
                        }
                    }
                    _ => {
                        passthrough += 1;
                        d0
                    }
                }
            };
            if decision.action == Action::None && decision.effect == HubEffect::None {
                continue;
            }
            want.push(Planned {
                path: p.clone(),
                decision,
                seen_local: lsn.get(p).cloned(),
                seen_remote: rsn.get(p).cloned(),
                seen_hub: hub.state(p),
            });
        }
        // 順序：先傳輸、再只動基準、再回收、問題殿後；同級維持路徑順序（穩定排序）。
        assert!(
            items
                .windows(2)
                .all(|w| (rank_spec(&w[0].decision.action), &w[0].path)
                    < (rank_spec(&w[1].decision.action), &w[1].path)),
            "順序不對: {:?}",
            items
                .iter()
                .map(|i| (&i.path, &i.decision.action))
                .collect::<Vec<_>>()
        );
        // 內容：兩邊都轉成「路徑 → 項目」再比。
        let got_map: BTreeMap<&str, &Planned> =
            items.iter().map(|i| (i.path.as_str(), i)).collect();
        let want_map: BTreeMap<&str, &Planned> =
            want.iter().map(|i| (i.path.as_str(), i)).collect();
        assert_eq!(got_map.len(), items.len(), "同一路徑出現兩次");
        assert_eq!(got_map, want_map, "L={ls:?}\nR={rs:?}\nbase={base:?}");
    }
    assert!(
        collisions > 500 && ambiguous_hits > 200 && bad_names > 100 && passthrough > 1_000,
        "{collisions}/{ambiguous_hits}/{bad_names}/{passthrough}"
    );
}

/// 規格版：哪些動作會「寫」本機檔案（和產品裡的 `Action::writes_local` 各寫各的）。
fn spec_writes_local(a: &Action) -> bool {
    matches!(
        a,
        Action::DownloadRemoteRecycleLocalOld
            | Action::RedownloadRemoteOverDelete
            | Action::DownloadNew
    )
}

fn rank_spec(a: &Action) -> u8 {
    match a {
        Action::UploadLocalKeepRemoteOld
        | Action::DownloadRemoteRecycleLocalOld
        | Action::ReuploadLocalOverDelete
        | Action::RedownloadRemoteOverDelete
        | Action::UploadNew
        | Action::DownloadNew => 0,
        Action::RecycleLocal | Action::RecycleRemote => 2,
        Action::Problem(_) => 3,
        _ => 1,
    }
}

/// 給 `planning_...` 用：同一份規格，吃 &[String]，回 &str 集合的查詢。
fn spec_clashes_general(paths: &[String]) -> BTreeSet<&str> {
    // 字母表之外的路徑（"x/NUL.txt"、"ok"）：標準名＝自己，所以不會和任何字母表路徑碰撞。
    let alphabet_only: Vec<String> = paths
        .iter()
        .filter(|p| p.split('/').all(|c| ALPHABET.contains(&c)))
        .cloned()
        .collect();
    let flagged = spec_clashes(&alphabet_only);
    paths
        .iter()
        .filter(|p| flagged.contains(*p))
        .map(String::as_str)
        .collect()
}

#[test]
fn the_guard_only_ever_filters_the_plan_and_off_equals_the_bare_planner() {
    let mut r = Rng::new(20);
    let mut removed_total = 0u32;
    let mut kept_total = 0u32;
    for _ in 0..4_000 {
        let pool: Vec<String> = (0..r.range(1, 7)).map(|i| format!("p{i}")).collect();
        let base: BTreeMap<String, Baseline> = pool
            .iter()
            .filter(|_| r.chance(2, 3))
            .map(|p| {
                (
                    p.clone(),
                    Baseline {
                        local: fp(1),
                        remote: fp(1),
                    },
                )
            })
            .collect();
        let (ls, rs) = (rand_scan(&mut r, &pool), rand_scan(&mut r, &pool));
        let hub = Hub::new(MemJournal::new());
        let bare = plan_round_with(
            PairKind::Plain,
            &hub,
            &base,
            &ls,
            &rs,
            PlanConfig::default(),
        );
        let RoundPlan::Planned(bare_items) = bare else {
            panic!()
        };

        // 保險全關：和底層規劃逐項相同。
        let mut off = Guard::new(GuardConfig::OFF);
        let RoundPlan::Planned(off_items) = off.plan(PairKind::Plain, &hub, &base, &ls, &rs, 5_000)
        else {
            panic!()
        };
        assert_eq!(off_items, bare_items);

        // 標準守門員（保險絲關掉，單看二次確認）：只會濾掉項目，而且濾掉的只有
        // 「雲端沒看見、基準有、結論是本機進回收／清基準」那兩種。
        let mut g = Guard::new(GuardConfig {
            breaker: None,
            ..GuardConfig::standard(0)
        });
        let RoundPlan::Planned(items) = g.plan(PairKind::Plain, &hub, &base, &ls, &rs, 5_000)
        else {
            panic!()
        };
        for it in &items {
            assert!(bare_items.contains(it), "守門員憑空多出 {it:?}");
        }
        for it in &bare_items {
            if !items.contains(it) {
                removed_total += 1;
                assert!(
                    matches!(
                        it.decision.action,
                        Action::RecycleLocal | Action::DropBaseline
                    ) && it.seen_remote.is_none()
                        && base.contains_key(&it.path),
                    "被濾掉的不是『雲端消失』: {it:?}"
                );
                assert!(g.held_back().contains(&it.path));
            } else {
                kept_total += 1;
            }
        }
        assert_eq!(
            g.held_back().len(),
            bare_items.len() - items.len(),
            "擋下的數量要和少掉的項目一致"
        );
    }
    assert!(
        removed_total > 300 && kept_total > 1_000,
        "{removed_total}/{kept_total}"
    );
}
