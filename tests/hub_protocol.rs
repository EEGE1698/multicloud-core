//! 樞紐（雲↔本機↔雲）的指定情境測試：每一條都是一個你會在意的「如果…會怎樣」。
//!
//! 「崩潰掃描」：同一個情境，讓程式在第 0、1、2…個「會改動東西的步驟」之前崩潰，
//! 逐一重開、復原、繼續，每一個崩潰點都要走到同樣正確的終點。

mod common;

use common::exec::Stop;
use common::fake_store::Edit;
use common::hub_world::*;
use common::plain_world::{PlainConfig, PlainWorld};
use sync_core::model::HashKind;
use sync_core::store::{Store, StoreError};
use sync_core::sync::hub::{HubState, HubView};
use sync_core::sync::retention::{Retention, RetentionUnit};

const DATA: &[u8] = b"data";

fn hours(n: u32) -> Retention {
    Retention {
        amount: n,
        unit: RetentionUnit::Hours,
    }
}

fn world(ret: Retention) -> HubWorld {
    HubWorld::new(&HubConfig::two_kinds(ret), 1)
}

/// 一個檔案放在樞紐，已同步到兩朵雲，還沒開始算保留期。
fn synced(ret: Retention, path: &str, content: &[u8]) -> HubWorld {
    let mut w = world(ret);
    w.local.user_write(path, content);
    w.settle(20, false).unwrap();
    assert_eq!(w.cloud_a.get(path).map(|v| v.as_slice()), Some(content));
    assert_eq!(w.cloud_b.get(path).map(|v| v.as_slice()), Some(content));
    assert_eq!(w.hub.state(path), Some(HubState::OnLocal));
    w
}

fn bytes(w: Option<&Vec<u8>>) -> Option<&[u8]> {
    w.map(|v| v.as_slice())
}

fn bin_has(store: &common::fake_store::FakeStore, path: &str, content: &[u8]) -> bool {
    store
        .bin()
        .iter()
        .any(|r| r.path == path && r.bytes == content)
}

fn no_violations(w: &HubWorld) {
    let v = w.faults.violations.borrow();
    assert!(v.is_empty(), "違反契約 {:?}\n{}", *v, w.dump());
}

fn full(w: &mut HubWorld) {
    w.round(RoundOpts::FULL)
        .unwrap_or_else(|e: Stop| panic!("{e:?}"));
}

// ---------------------------------------------------------------------
// 基本流程與保留期
// ---------------------------------------------------------------------

#[test]
fn clean_move_out_releases_only_the_hub_copy_and_never_touches_the_clouds() {
    let mut w = synced(hours(1), "a.txt", DATA);
    full(&mut w); // 起算
    assert!(w.local.contains("a.txt"));
    w.advance(3599);
    full(&mut w);
    assert!(w.local.contains("a.txt"), "差 1 秒，不能移出");
    w.advance(1);
    full(&mut w);

    assert!(!w.local.contains("a.txt"));
    assert_eq!(w.hub.state("a.txt"), Some(HubState::MovedOut));
    assert_eq!(bytes(w.cloud_a.get("a.txt")), Some(DATA));
    assert_eq!(bytes(w.cloud_b.get("a.txt")), Some(DATA));
    assert_eq!(w.local.released, vec![("a.txt".to_string(), DATA.to_vec())]);

    // 之後無論跑幾輪，兩朵雲都不能被當成「使用者刪了」而動到。
    for i in 0..10 {
        w.advance(100_000);
        w.round(RoundOpts {
            recover_first: i % 2 == 0,
            b_first: i % 3 == 0,
            move_out: true,
        })
        .unwrap();
    }
    assert_eq!(bytes(w.cloud_a.get("a.txt")), Some(DATA));
    assert_eq!(bytes(w.cloud_b.get("a.txt")), Some(DATA));
    assert!(w.cloud_a.bin().is_empty() && w.cloud_b.bin().is_empty());
    assert!(w.local.bin().is_empty());
    assert_eq!(w.hub.state("a.txt"), Some(HubState::MovedOut));
    no_violations(&w);
    w.converged_report().unwrap();
}

#[test]
fn default_retention_is_seven_days_to_the_second() {
    let mut w = synced(Retention::DEFAULT, "a.txt", DATA);
    full(&mut w);
    w.advance(7 * 86_400 - 1);
    full(&mut w);
    assert!(w.local.contains("a.txt"));
    w.advance(1);
    full(&mut w);
    assert!(!w.local.contains("a.txt"));
}

#[test]
fn retention_zero_moves_out_in_the_same_pass_that_verifies() {
    let mut w = synced(Retention::IMMEDIATE, "a.txt", DATA);
    full(&mut w);
    assert!(!w.local.contains("a.txt"));
    assert_eq!(w.hub.state("a.txt"), Some(HubState::MovedOut));
}

#[test]
fn editing_the_hub_copy_restarts_the_retention_clock() {
    let mut w = synced(hours(1), "a.txt", DATA);
    full(&mut w);
    w.advance(3000);
    w.local.user_write("a.txt", b"edited!");
    w.settle(20, false).unwrap(); // 新內容同步到兩朵雲
    full(&mut w); // 這時才重新起算
    w.advance(3599);
    full(&mut w);
    assert!(
        w.local.contains("a.txt"),
        "舊的驗證不能算數，保留期要從新內容重新起算"
    );
    w.advance(1);
    full(&mut w);
    assert!(!w.local.contains("a.txt"));
    assert_eq!(bytes(w.cloud_a.get("a.txt")), Some(&b"edited!"[..]));
    assert_eq!(bytes(w.cloud_b.get("a.txt")), Some(&b"edited!"[..]));
}

#[test]
fn a_cloud_without_hashes_never_allows_a_move_out() {
    let cfg = HubConfig {
        a_kinds: vec![],
        b_kinds: vec![HashKind::Md5],
        retention: Retention::IMMEDIATE,
    };
    let mut w = HubWorld::new(&cfg, 1);
    w.local.user_write("a.txt", DATA);
    for _ in 0..10 {
        w.advance(1_000_000);
        full(&mut w);
    }
    assert!(
        w.cloud_a.contains("a.txt") && w.cloud_b.contains("a.txt"),
        "同步本身要正常"
    );
    assert!(
        w.local.contains("a.txt"),
        "有一朵雲沒有雜湊就無法確認，不能移出"
    );
    assert!(w.local.released.is_empty());
    assert_eq!(w.hub.state("a.txt"), Some(HubState::OnLocal));
}

#[test]
fn a_pending_conflict_blocks_the_move_out() {
    let mut w = synced(Retention::IMMEDIATE, "a.txt", DATA);
    // 兩朵雲各改成不同內容 → 衝突。
    w.cloud_a.user_write("a.txt", b"from-A!");
    w.cloud_b.user_write("a.txt", b"from-B!");
    for _ in 0..6 {
        w.advance(10);
        full(&mut w);
    }
    assert!(w.local.released.is_empty(), "{}", w.dump());
    no_violations(&w);
}

// ---------------------------------------------------------------------
// 崩潰掃描
// ---------------------------------------------------------------------

/// 讓 `act` 在第 0、1、2…個會改動東西的步驟之前崩潰，逐一檢查。回傳探索了幾個崩潰點。
///
/// `min_points` 是下限：掃描空轉（`act` 什麼都沒做、或第一步就結束）時，迴圈照樣「全部通過」，
/// 這種假綠燈只能靠數量擋。數字取實測的一半上下——實測值隨世界的細節會動，但不會掉到一半以下
/// 而不是有人改壞了東西。
fn sweep(
    min_points: u32,
    setup: impl Fn() -> HubWorld,
    act: impl Fn(&mut HubWorld) -> Result<(), Stop>,
    check: impl Fn(&mut HubWorld, u32),
) -> u32 {
    let mut crash_points = 0;
    for n in 0..600u32 {
        let mut w = setup();
        w.faults.arm_crash_in(n);
        match act(&mut w) {
            Ok(()) => {
                // 這個點之後不會再崩潰了：最後一次，不崩潰的版本也要檢查。
                w.faults.disarm();
                check(&mut w, n);
                assert!(
                    crash_points >= min_points,
                    "崩潰掃描只探索了 {crash_points} 個點，至少該有 {min_points}（掃描可能空轉了）"
                );
                return crash_points;
            }
            Err(Stop::Crash) => {
                crash_points += 1;
                w.faults.restart();
                check(&mut w, n);
            }
            Err(Stop::Fail(m)) => panic!("崩潰點 {n}: 不該回 Fail: {m}"),
        }
    }
    panic!("掃了 600 個崩潰點還沒掃完");
}

/// 連跑 `k` 輪。崩潰倒數橫跨所有輪次：樞紐的兩組同步是前後腳（A 的效果讓 B 的計畫過期，
/// B 要到下一輪才動手），只掃第一輪就會漏掉「B 那一腳」的所有崩潰點。
fn rounds(w: &mut HubWorld, opts: RoundOpts, k: usize) -> Result<(), Stop> {
    for _ in 0..k {
        w.round(opts)?;
    }
    Ok(())
}

/// 崩潰之後的兩種收尾：照規矩先復原，或是先不復原就又跑了幾輪（規矩之外的最壞情況）。
fn finish(w: &mut HubWorld, variant: u32, move_out: bool) {
    w.faults.disarm();
    w.faults.restart();
    if variant == 1 {
        for i in 0..3 {
            let o = RoundOpts {
                recover_first: false,
                b_first: i % 2 == 0,
                move_out,
            };
            w.round(o).unwrap();
        }
    }
    w.settle(60, move_out)
        .unwrap_or_else(|e| panic!("收斂失敗: {e}"));
}

#[test]
fn crash_at_every_step_of_a_move_out_never_loses_or_recycles_anything() {
    for variant in 0..2 {
        let seen = std::cell::Cell::new((false, false));
        sweep(
            3,
            || synced(Retention::IMMEDIATE, "a.txt", DATA),
            |w| {
                rounds(
                    w,
                    RoundOpts {
                        recover_first: false,
                        b_first: false,
                        move_out: true,
                    },
                    4,
                )
            },
            |w, n| {
                if w.hub.state("a.txt") == Some(HubState::MovingOut) {
                    let (g, p) = seen.get();
                    if w.local.contains("a.txt") {
                        seen.set((g, true));
                    } else {
                        seen.set((true, p));
                    }
                }
                finish(w, variant, true);
                let ctx = format!("崩潰點 {n} 變體 {variant}\n{}", w.dump());
                assert_eq!(bytes(w.cloud_a.get("a.txt")), Some(DATA), "{ctx}");
                assert_eq!(bytes(w.cloud_b.get("a.txt")), Some(DATA), "{ctx}");
                assert!(
                    w.cloud_a.bin().is_empty() && w.cloud_b.bin().is_empty(),
                    "{ctx}"
                );
                assert!(!w.local.contains("a.txt"), "{ctx}");
                assert_eq!(w.hub.state("a.txt"), Some(HubState::MovedOut), "{ctx}");
                assert!(w.alerts.is_empty(), "{ctx}");
                no_violations(w);
            },
        );
        let (gone, present) = seen.get();
        assert!(
            gone,
            "掃描沒有走到「本機已釋放、日誌還在移出中」這個最危險的視窗"
        );
        assert!(present, "掃描沒有走到「日誌已寫移出中、本機還在」");
    }
}

#[test]
fn crash_at_every_step_of_a_first_upload_leaves_no_debris_and_no_bad_copies() {
    for variant in 0..2 {
        sweep(
            7,
            || {
                let mut w = world(hours(1));
                w.local.user_write("n.txt", b"brand-new");
                w
            },
            |w| rounds(w, RoundOpts::SYNC_ONLY, 4),
            |w, n| {
                // 崩潰當下，正式路徑上不能有半截或沒驗證的東西。
                for s in [&w.cloud_a, &w.cloud_b] {
                    if let Some(c) = s.get("n.txt") {
                        assert_eq!(
                            c.as_slice(),
                            b"brand-new",
                            "崩潰點 {n}: 正式路徑上出現不對的內容"
                        );
                    }
                }
                finish(w, variant, false);
                let ctx = format!("崩潰點 {n} 變體 {variant}\n{}", w.dump());
                for s in [&w.local, &w.cloud_a, &w.cloud_b] {
                    assert_eq!(bytes(s.get("n.txt")), Some(&b"brand-new"[..]), "{ctx}");
                    assert_eq!(s.staged_count(), 0, "{ctx}: 暫存檔殘骸沒收拾");
                }
                assert!(w.intents.open.is_empty(), "{ctx}");
                assert!(
                    w.cloud_a.bin().is_empty() && w.cloud_b.bin().is_empty(),
                    "{ctx}"
                );
                no_violations(w);
            },
        );
    }
}

#[test]
fn crash_at_every_step_of_pulling_a_cloud_edit_into_the_hub_and_across() {
    for variant in 0..2 {
        sweep(
            7,
            || {
                let mut w = synced(hours(1), "a.txt", DATA);
                w.cloud_a.user_write("a.txt", b"edited-in-A");
                w
            },
            |w| rounds(w, RoundOpts::SYNC_ONLY, 4),
            |w, n| {
                finish(w, variant, false);
                let ctx = format!("崩潰點 {n} 變體 {variant}\n{}", w.dump());
                for s in [&w.local, &w.cloud_a, &w.cloud_b] {
                    assert_eq!(bytes(s.get("a.txt")), Some(&b"edited-in-A"[..]), "{ctx}");
                    assert_eq!(s.staged_count(), 0, "{ctx}");
                }
                // 舊版本都留著。
                assert!(bin_has(&w.local, "a.txt", DATA), "{ctx}");
                assert!(bin_has(&w.cloud_b, "a.txt", DATA), "{ctx}");
                assert!(w.problems_a.is_empty() && w.problems_b.is_empty(), "{ctx}");
                no_violations(w);
            },
        );
    }
}

#[test]
fn crash_at_every_step_of_propagating_a_hub_copy_delete() {
    for variant in 0..2 {
        sweep(
            3,
            || {
                let mut w = synced(hours(1), "a.txt", DATA);
                w.local.user_delete("a.txt");
                w
            },
            |w| rounds(w, RoundOpts::SYNC_ONLY, 4),
            |w, n| {
                finish(w, variant, false);
                let ctx = format!("崩潰點 {n} 變體 {variant}\n{}", w.dump());
                assert!(
                    !w.local.contains("a.txt")
                        && !w.cloud_a.contains("a.txt")
                        && !w.cloud_b.contains("a.txt"),
                    "{ctx}"
                );
                // 不是真刪：兩朵雲的副本都在各自的回收區。
                assert!(bin_has(&w.cloud_a, "a.txt", DATA), "{ctx}");
                assert!(bin_has(&w.cloud_b, "a.txt", DATA), "{ctx}");
                assert_eq!(w.hub.state("a.txt"), Some(HubState::Deleted), "{ctx}");
                no_violations(w);
            },
        );
    }
}

#[test]
fn crash_at_every_step_of_propagating_a_cloud_delete_after_move_out() {
    for variant in 0..2 {
        sweep(
            2,
            || {
                let mut w = synced(Retention::IMMEDIATE, "a.txt", DATA);
                full(&mut w);
                assert!(!w.local.contains("a.txt"));
                w.cloud_a.user_delete("a.txt");
                w
            },
            |w| rounds(w, RoundOpts::FULL, 4),
            |w, n| {
                finish(w, variant, true);
                let ctx = format!("崩潰點 {n} 變體 {variant}\n{}", w.dump());
                assert!(
                    !w.local.contains("a.txt")
                        && !w.cloud_a.contains("a.txt")
                        && !w.cloud_b.contains("a.txt"),
                    "{ctx}"
                );
                assert!(
                    bin_has(&w.cloud_b, "a.txt", DATA),
                    "{ctx}：另一朵雲的副本要進回收，不能消失"
                );
                assert_eq!(w.hub.state("a.txt"), Some(HubState::Deleted), "{ctx}");
                no_violations(w);
            },
        );
    }
}

// ---------------------------------------------------------------------
// 移出的邊角
// ---------------------------------------------------------------------

#[test]
fn an_edit_between_verification_and_release_is_never_released_and_never_lost() {
    let mut w = synced(hours(1), "a.txt", DATA);
    let l = w.local.fingerprint_now("a.txt").unwrap();
    let a = w.cloud_a.fingerprint_now("a.txt").unwrap();
    let b = w.cloud_b.fingerprint_now("a.txt").unwrap();
    let proof = w
        .hub
        .begin_move_out("a.txt", Some(&l), Some(&a), Some(&b))
        .unwrap();
    // 證明發出之後、釋放之前，使用者改了檔案。
    w.local.user_write("a.txt", b"edited-just-now");
    assert_eq!(
        w.local.release_verified(proof),
        Err(StoreError::ChangedSinceVerified)
    );
    assert_eq!(
        bytes(w.local.get("a.txt")),
        Some(&b"edited-just-now"[..]),
        "檔案要原封不動"
    );
    assert!(w.local.released.is_empty());

    // 復原：本機還在、和雲端對不上 → 退回「在本機」；改過的內容傳到兩朵雲，舊版進回收。
    w.recover_all().unwrap();
    assert_eq!(w.hub.state("a.txt"), Some(HubState::OnLocal));
    w.settle(20, false).unwrap();
    assert_eq!(bytes(w.cloud_a.get("a.txt")), Some(&b"edited-just-now"[..]));
    assert_eq!(bytes(w.cloud_b.get("a.txt")), Some(&b"edited-just-now"[..]));
    assert!(bin_has(&w.cloud_a, "a.txt", DATA) && bin_has(&w.cloud_b, "a.txt", DATA));
    no_violations(&w);
}

#[test]
fn a_journal_that_cannot_record_moving_out_releases_nothing() {
    let mut w = synced(hours(1), "a.txt", DATA);
    full(&mut w); // 起算（這一步會寫日誌，先讓它過）
    w.advance(3600);
    w.hub.journal().fail_puts.set(1); // 下一次寫日誌（＝「移出中」）一定失敗
    full(&mut w);
    assert!(w.local.contains("a.txt"), "日誌寫不進去，不能移出");
    assert!(w.local.released.is_empty());
    assert_eq!(w.hub.state("a.txt"), Some(HubState::OnLocal));
    full(&mut w); // 日誌恢復，下一輪就能移出
    assert!(!w.local.contains("a.txt"));
    no_violations(&w);
}

#[test]
fn a_cloud_edit_right_before_release_blocks_the_move_out() {
    // 驗證通過之後、釋放之前，A 的內容變了：begin 當下 A 與本機對不上就不發證明。
    let mut w = synced(hours(1), "a.txt", DATA);
    full(&mut w);
    w.advance(3600);
    w.cloud_a.user_write("a.txt", b"A-changed");
    // 這一輪的規劃會先把 A 的修改拉回樞紐（待辦），所以不會移出。
    full(&mut w);
    assert!(w.local.released.is_empty(), "{}", w.dump());
    no_violations(&w);
}

// ---------------------------------------------------------------------
// 移出之後
// ---------------------------------------------------------------------

#[test]
fn a_cloud_edit_after_move_out_comes_back_and_restarts_the_timer() {
    let mut w = synced(hours(1), "a.txt", DATA);
    full(&mut w);
    w.advance(3600);
    full(&mut w);
    assert!(!w.local.contains("a.txt"));

    w.cloud_a.user_write("a.txt", b"edited-in-A");
    w.settle(20, false).unwrap();
    // 拉回樞紐、傳到 B，舊版進回收。
    assert_eq!(bytes(w.local.get("a.txt")), Some(&b"edited-in-A"[..]));
    assert_eq!(bytes(w.cloud_b.get("a.txt")), Some(&b"edited-in-A"[..]));
    assert!(bin_has(&w.cloud_b, "a.txt", DATA));
    assert_eq!(w.hub.state("a.txt"), Some(HubState::OnLocal));

    // 計時從新內容驗證後重新開始。
    full(&mut w);
    w.advance(3599);
    full(&mut w);
    assert!(w.local.contains("a.txt"));
    w.advance(1);
    full(&mut w);
    assert!(!w.local.contains("a.txt"));
    no_violations(&w);
}

#[test]
fn deleting_a_cloud_copy_after_move_out_recycles_the_other_cloud_copy_once() {
    let mut w = synced(Retention::IMMEDIATE, "a.txt", DATA);
    full(&mut w);
    w.cloud_a.user_delete("a.txt");
    w.settle(20, true).unwrap();
    assert!(
        !w.cloud_a.contains("a.txt") && !w.cloud_b.contains("a.txt") && !w.local.contains("a.txt")
    );
    assert!(
        bin_has(&w.cloud_b, "a.txt", DATA),
        "B 的副本進回收，沒有消失"
    );
    assert_eq!(w.hub.state("a.txt"), Some(HubState::Deleted));
    // 再過多少輪都不再動。
    let before = w.stats.clone();
    w.settle(5, true).unwrap();
    assert_eq!(w.stats.real_actions, before.real_actions);
    no_violations(&w);
}

#[test]
fn recreating_a_moved_out_path_in_the_hub_syncs_to_both_clouds_and_keeps_old_versions() {
    let mut w = synced(Retention::IMMEDIATE, "a.txt", DATA);
    full(&mut w);
    w.local.user_write("a.txt", b"second-life");
    w.settle(20, false).unwrap();
    for s in [&w.local, &w.cloud_a, &w.cloud_b] {
        assert_eq!(bytes(s.get("a.txt")), Some(&b"second-life"[..]));
    }
    assert!(bin_has(&w.cloud_a, "a.txt", DATA) && bin_has(&w.cloud_b, "a.txt", DATA));
    no_violations(&w);
}

// ---------------------------------------------------------------------
// 兩組同步之間的互動
// ---------------------------------------------------------------------

#[test]
fn deleting_the_hub_copy_recycles_both_cloud_copies_not_destroys_them() {
    let mut w = synced(hours(1), "a.txt", DATA);
    w.local.user_delete("a.txt");
    w.settle(20, false).unwrap();
    assert!(!w.cloud_a.contains("a.txt") && !w.cloud_b.contains("a.txt"));
    assert!(bin_has(&w.cloud_a, "a.txt", DATA) && bin_has(&w.cloud_b, "a.txt", DATA));
    assert_eq!(w.hub.state("a.txt"), Some(HubState::Deleted));
    no_violations(&w);
}

#[test]
fn edit_beats_delete_across_the_two_clouds_in_either_execution_order() {
    for b_first in [false, true] {
        for edited_cloud in 0..2 {
            let mut w = synced(hours(1), "a.txt", DATA);
            // 同時：使用者刪了樞紐這份，又有一朵雲的副本被改了。
            w.local.user_delete("a.txt");
            if edited_cloud == 0 {
                w.cloud_a.user_write("a.txt", b"edit-wins");
            } else {
                w.cloud_b.user_write("a.txt", b"edit-wins");
            }
            for i in 0..8 {
                w.round(RoundOpts {
                    recover_first: true,
                    b_first: b_first ^ (i % 2 == 1),
                    move_out: false,
                })
                .unwrap();
            }
            let ctx = format!("b_first={b_first} 改的是雲{edited_cloud}\n{}", w.dump());
            for s in [&w.local, &w.cloud_a, &w.cloud_b] {
                assert_eq!(bytes(s.get("a.txt")), Some(&b"edit-wins"[..]), "{ctx}");
            }
            assert!(w.problems_a.is_empty() && w.problems_b.is_empty(), "{ctx}");
            assert!(w.holds(DATA), "{ctx}：舊版本不見了");
            no_violations(&w);
        }
    }
}

/// 兩朵雲各被改成不同的內容。要的行為：回報衝突、兩邊都不動；不是默默讓後做的那個贏。
fn two_clouds_edited_differently(w: &mut HubWorld, b_first: bool) {
    w.cloud_a.user_write("a.txt", b"edit-from-A!");
    w.cloud_b.user_write("a.txt", b"edit-from-B!");
    for i in 0..6 {
        w.round(RoundOpts {
            recover_first: true,
            b_first: b_first ^ (i % 2 == 1),
            move_out: false,
        })
        .unwrap();
    }
}

fn assert_conflict_is_visible(w: &HubWorld, ctx: &str) {
    let conflicts = w.problems_a.len() + w.problems_b.len();
    assert!(
        conflicts >= 1,
        "{ctx}：兩朵雲被改成不同內容，卻沒有回報衝突（默默讓某一邊贏了）\n{}",
        w.dump()
    );
    // 兩個版本都還活著（不是被覆蓋進回收區）。
    let live = |c: &[u8]| {
        [&w.local, &w.cloud_a, &w.cloud_b]
            .iter()
            .any(|s| s.get("a.txt").map(|v| v.as_slice()) == Some(c))
    };
    assert!(
        live(b"edit-from-A!") && live(b"edit-from-B!"),
        "{ctx}：某個版本不在原處了\n{}",
        w.dump()
    );
}

#[test]
fn two_clouds_edited_differently_is_a_visible_conflict_not_last_writer_wins() {
    for b_first in [false, true] {
        let mut w = synced(hours(1), "a.txt", DATA);
        two_clouds_edited_differently(&mut w, b_first);
        assert_conflict_is_visible(&w, &format!("b_first={b_first}"));
        no_violations(&w);
    }
}

#[test]
fn the_conflict_test_also_passes_with_only_the_stores_conditional_recycle() {
    // 縱深防禦：執行器自己的早期檢查拿掉，後端的條件式回收仍然把衝突擋住。
    for b_first in [false, true] {
        let mut w = synced(hours(1), "a.txt", DATA);
        w.skip_precheck = true;
        two_clouds_edited_differently(&mut w, b_first);
        assert_conflict_is_visible(&w, &format!("skip_precheck b_first={b_first}"));
        no_violations(&w);
    }
}

#[test]
fn the_conflict_test_has_teeth_it_fails_when_both_defenses_are_removed() {
    // 測試的測試：把兩道防線都拿掉，上面那個測試必須失敗，否則它根本沒在檢查東西。
    let mut caught = false;
    for b_first in [false, true] {
        let mut w = synced(hours(1), "a.txt", DATA);
        w.skip_precheck = true;
        w.local.ignore_expect = true;
        w.cloud_a.ignore_expect = true;
        w.cloud_b.ignore_expect = true;
        two_clouds_edited_differently(&mut w, b_first);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_conflict_is_visible(&w, "no defenses");
        }));
        caught |= r.is_err();
    }
    assert!(caught, "兩道防線都拿掉了，衝突測試卻照樣通過——它沒有牙齒");
}

// ---------------------------------------------------------------------
// 讀不到 ≠ 不存在（鐵律 1）
// ---------------------------------------------------------------------

#[test]
fn an_unreadable_hub_folder_recycles_nothing_in_the_clouds() {
    let mut w = synced(hours(1), "a.txt", DATA);
    w.local.offline.set(true); // 磁碟拔掉了：整個資料夾「看起來是空的」
    for _ in 0..5 {
        w.round(RoundOpts::FULL).unwrap();
    }
    assert!(w.cloud_a.bin().is_empty() && w.cloud_b.bin().is_empty());
    assert!(w.cloud_a.contains("a.txt") && w.cloud_b.contains("a.txt"));
    assert!(w.stats.aborted >= 10, "兩組都該中止");
    w.local.offline.set(false);
    w.settle(10, false).unwrap();
    assert!(w.cloud_a.bin().is_empty() && w.cloud_b.bin().is_empty());
    assert_eq!(bytes(w.local.get("a.txt")), Some(DATA));
}

#[test]
fn an_offline_cloud_is_not_a_deleted_cloud_and_blocks_move_outs() {
    let mut w = synced(Retention::IMMEDIATE, "a.txt", DATA);
    w.cloud_a.offline.set(true);
    for _ in 0..3 {
        w.round(RoundOpts::FULL).unwrap();
    }
    assert!(w.local.contains("a.txt"), "有一朵雲連不上，不能移出");
    assert!(w.cloud_b.bin().is_empty());
    w.cloud_a.offline.set(false);
    full(&mut w);
    assert!(!w.local.contains("a.txt"));
    assert!(w.cloud_a.bin().is_empty() && w.cloud_b.bin().is_empty());
}

#[test]
fn a_delete_made_while_a_cloud_was_offline_reaches_it_when_it_returns() {
    let mut w = synced(hours(1), "a.txt", DATA);
    w.cloud_a.offline.set(true);
    w.local.user_delete("a.txt");
    w.round(RoundOpts::SYNC_ONLY).unwrap();
    assert!(!w.cloud_b.contains("a.txt"), "B 連得上，照常處理");
    assert!(w.cloud_a.contains("a.txt"), "A 連不上，不能動");
    w.cloud_a.offline.set(false);
    w.settle(10, false).unwrap();
    assert!(!w.cloud_a.contains("a.txt"));
    assert!(bin_has(&w.cloud_a, "a.txt", DATA) && bin_has(&w.cloud_b, "a.txt", DATA));
}

// ---------------------------------------------------------------------
// 傳輸本身：壞資料到不了正式路徑
// ---------------------------------------------------------------------

#[test]
fn a_corrupted_transfer_never_shows_up_at_the_final_path() {
    let mut w = world(hours(1));
    w.local.user_write("n.txt", b"brand-new");
    w.faults.set_corrupt_permille(1000); // 每次寫都損毀
    for _ in 0..4 {
        w.round(RoundOpts::SYNC_ONLY).unwrap();
        assert!(
            !w.cloud_a.contains("n.txt") && !w.cloud_b.contains("n.txt"),
            "壞的內容出現在正式路徑上"
        );
        assert_eq!(
            w.cloud_a.staged_count() + w.cloud_b.staged_count(),
            0,
            "壞的暫存檔要丟掉"
        );
    }
    assert!(w.stats.soft_failures >= 4);
    w.faults.set_corrupt_permille(0);
    w.settle(10, false).unwrap();
    assert_eq!(bytes(w.cloud_a.get("n.txt")), Some(&b"brand-new"[..]));
    assert_eq!(bytes(w.cloud_b.get("n.txt")), Some(&b"brand-new"[..]));
    no_violations(&w);
}

#[test]
fn a_file_the_user_creates_while_our_transfer_is_in_flight_is_never_overwritten() {
    // 雲端有新檔、本機沒有 → 下載。使用者在下載進行到第 k 次操作之前，在本機建了同名的檔案。
    // 不論落在哪個時間點：使用者的檔案原封不動、雲端的版本也不能丟。
    let cfg = PlainConfig {
        remote_kinds: vec![HashKind::Md5],
        remote_preserves_mtime: true,
    };
    for k in 0..16u32 {
        let mut w = PlainWorld::new(&cfg, 1);
        w.remote.user_write("n.txt", b"from-cloud");
        w.local
            .schedule(k, Edit::Write("n.txt".into(), b"USER-FILE!".to_vec()));
        w.round().unwrap();
        if w.local.scheduled_count() > 0 {
            // 這一輪的操作次數不到 k：使用者的動作根本沒發生，再大的 k 也一樣。
            assert!(k >= 6, "掃描範圍太小，沒走到傳輸的關鍵步驟");
            break;
        }
        w.settle(20).unwrap_or_else(|e| panic!("k={k}: {e}"));
        let ctx = format!("k={k}\n{}", w.dump());
        // 使用者的檔案還在（要麼原處，要麼已經傳到雲端）；雲端那版也還在（活著或在回收區）。
        let user_alive = [&w.local, &w.remote]
            .iter()
            .any(|s| s.get("n.txt").map(|v| v.as_slice()) == Some(&b"USER-FILE!"[..]));
        assert!(user_alive, "{ctx}：使用者的檔案不見了");
        let cloud_kept = [&w.local, &w.remote]
            .iter()
            .any(|s| s.all_contents().contains(b"from-cloud".as_slice()));
        assert!(cloud_kept, "{ctx}：雲端的版本不見了");
        assert!(w.faults.violations.borrow().is_empty(), "{ctx}");
        assert_eq!(w.local.staged_count() + w.remote.staged_count(), 0, "{ctx}");
    }
}

#[test]
fn a_torn_staged_copy_left_by_a_crash_is_discarded_never_rolled_forward() {
    // 崩潰發生在暫存檔寫到一半：暫存名下留著壞掉的檔案。重開後的收拾只能往前做完「完整且驗證過」
    // 的那一份；壞的必須丟掉，正式路徑上不能出現它（否則下一輪會把它當成使用者的修改傳出去）。
    use common::exec::settle_intents;
    let cfg = PlainConfig {
        remote_kinds: vec![HashKind::Md5],
        remote_preserves_mtime: true,
    };
    for upload in [true, false] {
        let (mut saw_torn, mut saw_whole) = (false, false);
        for n in 0..40u32 {
            let mut w = PlainWorld::new(&cfg, 1);
            if upload {
                w.local.user_write("n.txt", b"brand-new");
            } else {
                w.remote.user_write("n.txt", b"brand-new");
            }
            w.faults.arm_crash_in(n);
            match w.round() {
                Ok(()) => break,
                Err(Stop::Crash) => {}
                Err(Stop::Fail(m)) => panic!("崩潰點 {n}: {m}"),
            }
            w.faults.restart();
            let staged = if upload {
                w.remote.staged_contents()
            } else {
                w.local.staged_contents()
            };
            let whole_before = staged.iter().any(|c| c.as_slice() == b"brand-new");
            saw_torn |= staged.iter().any(|c| c.as_slice() != b"brand-new");
            saw_whole |= whole_before;
            settle_intents(
                &w.faults,
                &mut w.log,
                &mut w.intents,
                &mut [&mut w.local, &mut w.remote],
            )
            .unwrap();
            let dst = if upload { &w.remote } else { &w.local };
            let ctx = format!("上傳={upload} 崩潰點 {n}\n{}", w.dump());
            if let Some(c) = dst.get("n.txt") {
                assert_eq!(
                    c.as_slice(),
                    b"brand-new",
                    "{ctx}：壞掉的暫存檔被放上正式路徑"
                );
            }
            if whole_before {
                assert!(
                    dst.contains("n.txt"),
                    "{ctx}：完整且驗證過的暫存檔沒有往前做完"
                );
            }
            assert_eq!(dst.staged_count(), 0, "{ctx}：暫存檔殘骸沒收拾");
            assert!(w.intents.open.is_empty(), "{ctx}：意圖沒結案");
            w.settle(20).unwrap_or_else(|e| panic!("{ctx}：{e}"));
            assert_eq!(
                bytes(w.local.get("n.txt")),
                Some(&b"brand-new"[..]),
                "{ctx}"
            );
            assert_eq!(
                bytes(w.remote.get("n.txt")),
                Some(&b"brand-new"[..]),
                "{ctx}"
            );
            assert!(w.faults.violations.borrow().is_empty(), "{ctx}");
        }
        assert!(
            saw_torn,
            "上傳={upload}：掃描沒有走到「暫存檔寫到一半崩潰」"
        );
        assert!(
            saw_whole,
            "上傳={upload}：掃描沒有走到「暫存檔完整、只差放上去」"
        );
    }
}

#[test]
fn if_every_copy_is_destroyed_during_a_half_done_move_out_recovery_moves_on_and_raises_an_alert() {
    // 最糟的視窗：本機已釋放、日誌還寫「移出中」，這時兩朵雲上的副本被使用者弄掉了。
    // 內容哪裡都找不到：復原不能卡死在這個路徑，但一定要大聲告警——不能悄悄記成「已移出」。
    let mut found = false;
    for n in 0..600u32 {
        let mut w = synced(Retention::IMMEDIATE, "a.txt", DATA);
        w.faults.arm_crash_in(n);
        let r = w.round(RoundOpts {
            recover_first: false,
            b_first: false,
            move_out: true,
        });
        match r {
            Ok(()) => break,
            Err(Stop::Crash) => {}
            Err(Stop::Fail(m)) => panic!("崩潰點 {n}: {m}"),
        }
        w.faults.restart();
        if w.hub.state("a.txt") != Some(HubState::MovingOut) || w.local.contains("a.txt") {
            continue;
        }
        found = true;
        w.cloud_a.user_delete("a.txt");
        w.cloud_b.user_delete("a.txt");
        w.recover_all().unwrap();
        let ctx = format!("崩潰點 {n}\n{}", w.dump());
        assert_eq!(
            w.hub.state("a.txt"),
            Some(HubState::MovedOut),
            "{ctx}：復原卡死"
        );
        assert!(
            w.alerts.iter().any(|(p, _)| p == "a.txt"),
            "{ctx}：內容哪裡都找不到卻沒有告警"
        );
        w.settle(20, true).unwrap_or_else(|e| panic!("{ctx}：{e}"));
        no_violations(&w);
        break;
    }
    assert!(found, "掃描沒有走到「本機已釋放、日誌還在移出中」");
}
