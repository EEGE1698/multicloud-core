//! 隨機多步驟測試：使用者亂改、程式在任意步驟崩潰、暫時性失敗、傳輸損毀、一輪進行到一半使用者又動手，
//! 然後檢查幾條不能破的線。種子固定，失敗可重現（訊息開頭有種子）。
//!
//! 不變式（每一輪之後）：
//!
//! - 沒有違反後端契約（放行時兩朵雲沒有都握有相同內容、復原計畫與 resume 矛盾…）。
//! - 內容單調：這一輪開始前存在的任何內容（活檔案＋回收區），輪後仍在，
//!   除非是「使用者自己在這一輪中途弄掉的」。程式只能搬進回收，不能讓內容消失。
//!
//! 收斂（故障全停後）：
//!
//! - 在有限輪內安靜下來（不來回震盪）。
//! - 有雜湊的世界：兩側一致，或明確回報了「確實存在的」衝突。
//! - 樞紐：保留期過後，所有乾淨的檔案都移出了；沒有雜湊的雲永遠不移出。

mod common;

use common::exec::Stop;
use common::faults::Faults;
use common::hub_world::*;
use common::plain_world::*;
use common::rng::Rng;
use std::collections::BTreeSet;
use sync_core::model::HashKind;
use sync_core::sync::guard::GuardConfig;
use sync_core::sync::hub::HubState;
use sync_core::sync::hub::HubView;
use sync_core::sync::retention::{Retention, RetentionUnit};

#[derive(Clone, Copy)]
struct Knobs {
    crashes: bool,
    io_faults: bool,
    corruption: bool,
    mid_round: bool,
    /// 只給「測試的測試」用：關掉執行器的前提複查。
    skip_precheck: bool,
    /// 套上正式設定的守門員（保險絲＋二次確認），並讓時間大步往前走。
    guarded: bool,
    /// 雲端索引延遲（列表一定延遲，單點查詢隨機跟著延遲）。
    lag: bool,
}

/// 各種事件累計次數：確認隨機測試真的走到了那些情境，不是空轉。
#[derive(Default, Debug)]
struct Cov {
    runs: u64,
    rounds: u64,
    crashes: u64,
    injected_io: u64,
    real_actions: u64,
    skipped_stale: u64,
    blocked: u64,
    aborted: u64,
    moved_out: u64,
    recoveries: u64,
    corrupt_caught: u64,
    problems_seen: u64,
    alerts: u64,
    held_back: u64,
    halted: u64,
}

impl Cov {
    fn add(
        &mut self,
        stats: &common::exec::Stats,
        faults: &Faults,
        log: &[String],
        problems: usize,
        alerts: usize,
    ) {
        self.runs += 1;
        self.rounds += stats.rounds;
        self.crashes += faults.crashes.get();
        self.injected_io += faults.injected_io.get();
        self.real_actions += stats.real_actions;
        self.skipped_stale += stats.skipped_stale;
        self.blocked += stats.blocked;
        self.aborted += stats.aborted;
        self.moved_out += stats.moved_out;
        self.recoveries += stats.recoveries;
        self.held_back += stats.held_back;
        self.halted += stats.halted;
        self.corrupt_caught += log.iter().filter(|l| l.contains("傳完驗證不符")).count() as u64;
        self.problems_seen += problems as u64;
        self.alerts += alerts as u64;
    }
}

/// 每個測試的種子數。環境變數 `SYNC_RANDOM_SCALE` 可把它整個乘上去（預設 1），想搜得更廣時用：
/// `SYNC_RANDOM_SCALE=30 cargo test --release --test sync_random`
fn seeds(base: u64) -> std::ops::Range<u64> {
    let scale = std::env::var("SYNC_RANDOM_SCALE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1);
    0..base * scale
}

const ALL: Knobs = Knobs {
    crashes: true,
    io_faults: true,
    corruption: true,
    mid_round: true,
    skip_precheck: false,
    guarded: false,
    lag: false,
};
const CALM: Knobs = Knobs {
    crashes: false,
    io_faults: false,
    corruption: false,
    mid_round: false,
    skip_precheck: false,
    guarded: false,
    lag: false,
};
const GUARDED_ALL: Knobs = Knobs {
    guarded: true,
    lag: true,
    ..ALL
};
const GUARDED_CALM: Knobs = Knobs {
    guarded: true,
    lag: true,
    ..CALM
};

fn set_faults(f: &Faults, rng: &mut Rng, k: Knobs, hash_capable: bool) {
    f.disarm();
    f.restart();
    if k.crashes && rng.chance(1, 3) {
        f.arm_crash_in(rng.below(30) as u32);
    }
    if k.io_faults && rng.chance(1, 3) {
        f.set_io_fail_permille(60);
    }
    // 沒有雜湊的雲分不出「同大小但損毀」，這是已知限制，不在這裡注入。
    if k.corruption && hash_capable && rng.chance(1, 4) {
        f.set_corrupt_permille(150);
    }
}

fn check_round(
    seed: u64,
    step: usize,
    before: &BTreeSet<Vec<u8>>,
    after: &BTreeSet<Vec<u8>>,
    destroyed: &[Vec<u8>],
    faults: &Faults,
    dump: impl Fn() -> String,
) {
    let v = faults.violations.borrow();
    assert!(
        v.is_empty(),
        "種子 {seed} 第 {step} 步：違反契約 {:?}\n{}",
        *v,
        dump()
    );
    for c in before {
        if !after.contains(c) && !destroyed.contains(c) {
            panic!(
                "種子 {seed} 第 {step} 步：內容憑空消失 {:?}\n{}",
                String::from_utf8_lossy(c),
                dump()
            );
        }
    }
}

// ---------------------------------------------------------------------
// 一般本機↔雲
// ---------------------------------------------------------------------

fn run_plain(seed: u64, cfg: &PlainConfig, steps: usize, k: Knobs, cov: &mut Cov) {
    let mut rng = Rng::new(seed);
    let mut w = PlainWorld::new(cfg, seed);
    w.skip_precheck = k.skip_precheck;
    if k.guarded {
        w = w.with_guard(GuardConfig::standard(0));
    }
    if k.lag {
        w.remote
            .set_list_lag([0, 120, 1_800][rng.below(3) as usize]);
        w.remote.set_stat_lag(rng.chance(1, 2));
    }
    for step in 0..steps {
        if k.guarded && rng.chance(1, 4) {
            w.advance(rng.range(0, 1_500));
        }
        for _ in 0..rng.range(0, 3) {
            w.user_op(&mut rng);
        }
        set_faults(&w.faults, &mut rng, k, w.hash_capable);
        if k.mid_round && rng.chance(1, 2) {
            w.schedule_mid_round(&mut rng);
        }
        w.take_destroyed();
        let before = w.content_set();
        let r = w.round();
        let destroyed = w.take_destroyed();
        if let Err(Stop::Fail(m)) = &r {
            panic!("種子 {seed} 第 {step} 步：round 不該回 Fail: {m}");
        }
        w.local.clear_schedule();
        w.remote.clear_schedule();
        let after = w.content_set();
        check_round(seed, step, &before, &after, &destroyed, &w.faults, || {
            w.dump()
        });
    }
    if let Err(e) = w.settle(60) {
        panic!("種子 {seed}：{e}");
    }
    if w.hash_capable {
        if let Err(e) = w.converged_report() {
            panic!("種子 {seed}：{e}");
        }
    }
    cov.add(&w.stats, &w.faults, &w.log, w.problems.len(), 0);
}

fn plain_cfgs() -> Vec<(&'static str, PlainConfig)> {
    vec![
        (
            "md5",
            PlainConfig {
                remote_kinds: vec![HashKind::Md5],
                remote_preserves_mtime: true,
            },
        ),
        (
            "sha1,不保留mtime",
            PlainConfig {
                remote_kinds: vec![HashKind::Sha1],
                remote_preserves_mtime: false,
            },
        ),
        (
            "dropbox+md5",
            PlainConfig {
                remote_kinds: vec![HashKind::DropboxContent, HashKind::Md5],
                remote_preserves_mtime: true,
            },
        ),
        (
            "無雜湊",
            PlainConfig {
                remote_kinds: vec![],
                remote_preserves_mtime: true,
            },
        ),
    ]
}

#[test]
fn plain_calm_users_only() {
    let mut cov = Cov::default();
    for (_name, cfg) in plain_cfgs() {
        for seed in seeds(150) {
            run_plain(seed, &cfg, 40, CALM, &mut cov);
        }
    }
    eprintln!("plain_calm: {cov:?}");
    assert!(cov.real_actions > 5_000 && cov.skipped_stale == 0 && cov.crashes == 0);
}

#[test]
fn plain_with_every_fault() {
    let mut cov = Cov::default();
    for (_name, cfg) in plain_cfgs() {
        for seed in seeds(300) {
            run_plain(seed + 10_000, &cfg, 40, ALL, &mut cov);
        }
    }
    eprintln!("plain_faults: {cov:?}");
    // 確認各種情境真的發生過。
    assert!(cov.crashes > 500, "崩潰次數太少 {cov:?}");
    assert!(cov.injected_io > 1_000, "暫時性失敗太少 {cov:?}");
    assert!(cov.corrupt_caught > 20, "損毀被抓到的次數太少 {cov:?}");
    assert!(cov.blocked > 20, "意圖擋下的次數太少 {cov:?}");
    assert!(cov.problems_seen > 100, "衝突回報太少 {cov:?}");
    assert!(cov.aborted > 20, "掃描失敗中止太少 {cov:?}");
}

// ---------------------------------------------------------------------
// 雲↔本機↔雲
// ---------------------------------------------------------------------

fn run_hub(seed: u64, cfg: &HubConfig, steps: usize, k: Knobs, cov: &mut Cov) {
    let mut rng = Rng::new(seed);
    let mut w = HubWorld::new(cfg, seed);
    w.skip_precheck = k.skip_precheck;
    if k.guarded {
        w = w.with_guard(GuardConfig::standard(0));
    }
    if k.lag {
        for c in [&mut w.cloud_a, &mut w.cloud_b] {
            c.set_list_lag([0, 120, 1_800][rng.below(3) as usize]);
            c.set_stat_lag(rng.chance(1, 2));
        }
    }
    for step in 0..steps {
        if k.guarded && rng.chance(1, 4) {
            w.advance(rng.range(0, 1_500));
        }
        for _ in 0..rng.range(0, 3) {
            w.user_op(&mut rng);
        }
        set_faults(&w.faults, &mut rng, k, w.hash_capable);
        if k.mid_round && rng.chance(1, 2) {
            w.schedule_mid_round(&mut rng);
        }
        w.take_destroyed();
        let before = w.content_set();
        let opts = RoundOpts {
            recover_first: rng.chance(1, 2),
            b_first: rng.chance(1, 2),
            move_out: rng.chance(4, 5),
        };
        let r = w.round(opts);
        let destroyed = w.take_destroyed();
        if let Err(Stop::Fail(m)) = &r {
            panic!("種子 {seed} 第 {step} 步：round 不該回 Fail: {m}");
        }
        for s in [&mut w.local, &mut w.cloud_a, &mut w.cloud_b] {
            s.clear_schedule();
        }
        let after = w.content_set();
        check_round(seed, step, &before, &after, &destroyed, &w.faults, || {
            w.dump()
        });
    }

    if let Err(e) = w.settle(80, false) {
        panic!("種子 {seed}：{e}");
    }
    if w.hash_capable {
        if let Err(e) = w.converged_report() {
            panic!("種子 {seed}：{e}");
        }
    }

    // 保留期過後再跑幾輪：乾淨的檔案都該移出去。
    for _ in 0..3 {
        w.advance(w.retention_secs() + 1);
        if let Err(e) = w.settle(80, true) {
            panic!("種子 {seed}（移出階段）：{e}");
        }
    }
    let v = w.faults.violations.borrow().clone();
    assert!(v.is_empty(), "種子 {seed}：違反契約 {v:?}\n{}", w.dump());

    if w.hash_capable {
        if let Err(e) = w.converged_report() {
            panic!("種子 {seed}（移出後）：{e}");
        }
        for p in w.local.paths() {
            let clean = w.hub.state(&p) == Some(HubState::OnLocal)
                && !w.problems_a.contains_key(&p)
                && !w.problems_b.contains_key(&p)
                && w.cloud_a.get(&p) == w.local.get(&p)
                && w.cloud_b.get(&p) == w.local.get(&p);
            assert!(
                !clean,
                "種子 {seed}：{p} 已驗證、保留期已過、兩組都沒有待辦，卻沒有移出\n{}",
                w.dump()
            );
        }
        for (p, expect) in &w.alerts {
            assert!(
                w.alert_explained(expect),
                "種子 {seed}：{p} 告警「哪裡都找不到」，但使用者並沒有弄掉過這份內容——程式讓它憑空消失了\n{}",
                w.dump()
            );
        }
    } else {
        assert!(
            w.local.released.is_empty(),
            "種子 {seed}：有一朵雲沒有雜湊，卻放行了 {:?}\n{}",
            w.local.released,
            w.dump()
        );
    }
    cov.add(
        &w.stats,
        &w.faults,
        &w.log,
        w.problems_a.len() + w.problems_b.len(),
        w.alerts.len(),
    );
}

fn hub_cfgs() -> Vec<(&'static str, HubConfig)> {
    let h = |n| Retention {
        amount: n,
        unit: RetentionUnit::Hours,
    };
    vec![
        ("md5/quickxor 1h", HubConfig::two_kinds(h(1))),
        (
            "多種雜湊 立即",
            HubConfig {
                a_kinds: vec![HashKind::Sha1, HashKind::Md5],
                b_kinds: vec![HashKind::Md5, HashKind::DropboxContent],
                retention: Retention::IMMEDIATE,
            },
        ),
        (
            "同種雜湊 2h",
            HubConfig {
                a_kinds: vec![HashKind::Md5],
                b_kinds: vec![HashKind::Md5],
                retention: h(2),
            },
        ),
        (
            "A 無雜湊",
            HubConfig {
                a_kinds: vec![],
                b_kinds: vec![HashKind::Md5],
                retention: h(1),
            },
        ),
    ]
}

#[test]
fn hub_calm_users_only() {
    let mut cov = Cov::default();
    for (_name, cfg) in hub_cfgs() {
        for seed in seeds(150) {
            run_hub(seed, &cfg, 40, CALM, &mut cov);
        }
    }
    eprintln!("hub_calm: {cov:?}");
    assert!(cov.moved_out > 300 && cov.crashes == 0, "{cov:?}");
}

#[test]
fn hub_with_every_fault() {
    let mut cov = Cov::default();
    for (_name, cfg) in hub_cfgs() {
        for seed in seeds(300) {
            run_hub(seed + 20_000, &cfg, 40, ALL, &mut cov);
        }
    }
    eprintln!("hub_faults: {cov:?}");
    assert!(cov.crashes > 500, "崩潰次數太少 {cov:?}");
    assert!(cov.moved_out > 300, "移出次數太少 {cov:?}");
    assert!(cov.recoveries > 30, "崩潰復原次數太少 {cov:?}");
    assert!(cov.skipped_stale > 50, "過期計畫被擋下的次數太少 {cov:?}");
    assert!(cov.blocked > 20, "意圖擋下的次數太少 {cov:?}");
    assert!(cov.corrupt_caught > 20, "損毀被抓到的次數太少 {cov:?}");
    assert!(cov.problems_seen > 100, "衝突回報太少 {cov:?}");
    assert!(cov.aborted > 20, "掃描失敗中止太少 {cov:?}");
}

// ---------------------------------------------------------------------
// 縱深防禦：執行器動手前的早期檢查拿掉，安全性不變式仍然成立
// （因為回收本身是條件式的，由後端在搬的那一刻判斷）
// ---------------------------------------------------------------------

#[test]
fn safety_holds_even_without_the_executors_early_check_plain() {
    let k = Knobs {
        skip_precheck: true,
        ..ALL
    };
    let mut cov = Cov::default();
    for (_name, cfg) in plain_cfgs() {
        for seed in seeds(200) {
            run_plain(seed + 30_000, &cfg, 40, k, &mut cov);
        }
    }
    assert!(cov.crashes > 200, "{cov:?}");
}

#[test]
fn safety_holds_even_without_the_executors_early_check_hub() {
    let k = Knobs {
        skip_precheck: true,
        ..ALL
    };
    let mut cov = Cov::default();
    for (_name, cfg) in hub_cfgs() {
        for seed in seeds(200) {
            run_hub(seed + 40_000, &cfg, 40, k, &mut cov);
        }
    }
    assert!(cov.crashes > 200 && cov.moved_out > 100, "{cov:?}");
}

// ---------------------------------------------------------------------
// 守門員（保險絲＋二次確認）＋雲端索引延遲：同樣的不變式，同樣的故障，再加上時間大步往前走
// ---------------------------------------------------------------------

#[test]
fn plain_guarded_calm() {
    let mut cov = Cov::default();
    for (_name, cfg) in plain_cfgs() {
        for seed in seeds(150) {
            run_plain(seed + 50_000, &cfg, 40, GUARDED_CALM, &mut cov);
        }
    }
    eprintln!("plain_guarded_calm: {cov:?}");
    assert!(cov.real_actions > 2_000 && cov.crashes == 0, "{cov:?}");
    assert!(
        cov.held_back > 100,
        "守門員幾乎沒擋過任何東西，測試可能空轉 {cov:?}"
    );
}

#[test]
fn plain_guarded_with_every_fault() {
    let mut cov = Cov::default();
    for (_name, cfg) in plain_cfgs() {
        for seed in seeds(300) {
            run_plain(seed + 60_000, &cfg, 40, GUARDED_ALL, &mut cov);
        }
    }
    eprintln!("plain_guarded_faults: {cov:?}");
    assert!(cov.crashes > 500, "崩潰次數太少 {cov:?}");
    assert!(cov.injected_io > 1_000, "暫時性失敗太少 {cov:?}");
    assert!(cov.held_back > 200, "守門員擋下的次數太少 {cov:?}");
    assert!(cov.problems_seen > 50, "衝突回報太少 {cov:?}");
}

#[test]
fn hub_guarded_calm() {
    let mut cov = Cov::default();
    for (_name, cfg) in hub_cfgs() {
        for seed in seeds(150) {
            run_hub(seed + 70_000, &cfg, 40, GUARDED_CALM, &mut cov);
        }
    }
    eprintln!("hub_guarded_calm: {cov:?}");
    assert!(cov.moved_out > 200 && cov.crashes == 0, "{cov:?}");
    assert!(
        cov.held_back > 100,
        "守門員幾乎沒擋過任何東西，測試可能空轉 {cov:?}"
    );
}

#[test]
fn hub_guarded_with_every_fault() {
    let mut cov = Cov::default();
    for (_name, cfg) in hub_cfgs() {
        for seed in seeds(300) {
            run_hub(seed + 80_000, &cfg, 40, GUARDED_ALL, &mut cov);
        }
    }
    eprintln!("hub_guarded_faults: {cov:?}");
    assert!(cov.crashes > 500, "崩潰次數太少 {cov:?}");
    assert!(cov.moved_out > 200, "移出次數太少 {cov:?}");
    assert!(cov.recoveries > 30, "崩潰復原次數太少 {cov:?}");
    assert!(cov.held_back > 200, "守門員擋下的次數太少 {cov:?}");
    assert!(cov.problems_seen > 50, "衝突回報太少 {cov:?}");
}

/// 縱深防禦：守門員在，執行器的前提複查拿掉，安全性仍然成立。
#[test]
fn guarded_safety_holds_even_without_the_executors_early_check() {
    let k = Knobs {
        skip_precheck: true,
        ..GUARDED_ALL
    };
    let mut cov = Cov::default();
    for (_name, cfg) in plain_cfgs() {
        for seed in seeds(150) {
            run_plain(seed + 90_000, &cfg, 40, k, &mut cov);
        }
    }
    for (_name, cfg) in hub_cfgs() {
        for seed in seeds(150) {
            run_hub(seed + 95_000, &cfg, 40, k, &mut cov);
        }
    }
    assert!(cov.crashes > 300 && cov.held_back > 200, "{cov:?}");
}
