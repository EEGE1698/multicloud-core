//! 三道保險的世界級測試：同名／大小寫碰撞、檔名、大量變動保險絲、雲端消失的二次確認。
//!
//! 每一條都有「對照組」：把那一道保險拿掉（或關到最寬），同樣的情境會真的出事。
//! 沒有對照組的防護測試，可能只是在測一個本來就不會發生的事。

mod common;

use common::fake_store::FakeStore;
use common::hub_world::*;
use common::plain_world::{PlainConfig, PlainWorld};
use sync_core::model::HashKind;
use sync_core::names::BadName;
use sync_core::sync::breaker::BreakerLimits;
use sync_core::sync::confirm::ConfirmPolicy;
use sync_core::sync::decision::Problem;
use sync_core::sync::guard::GuardConfig;
use sync_core::sync::hub::{HubState, HubView};
use sync_core::sync::retention::Retention;

fn md5_cfg() -> PlainConfig {
    PlainConfig {
        remote_kinds: vec![HashKind::Md5],
        remote_preserves_mtime: true,
    }
}
fn no_hash_cfg() -> PlainConfig {
    PlainConfig {
        remote_kinds: vec![],
        remote_preserves_mtime: true,
    }
}
fn plain(guard: GuardConfig) -> PlainWorld {
    PlainWorld::new(&md5_cfg(), 7).with_guard(guard)
}
const STD: GuardConfig = GuardConfig::standard(0);
/// 只留二次確認，保險絲關掉（單獨看二次確認）。
const CONFIRM_ONLY: GuardConfig = GuardConfig {
    breaker: None,
    ..GuardConfig::standard(0)
};
/// 只留保險絲，二次確認關掉。
const BREAKER_ONLY: GuardConfig = GuardConfig {
    confirm: ConfirmPolicy::IMMEDIATE,
    ..GuardConfig::standard(0)
};

fn synced_plain(guard: GuardConfig, path: &str, content: &[u8]) -> PlainWorld {
    let mut w = plain(guard);
    w.local.user_write(path, content);
    w.settle(20).unwrap();
    assert_eq!(w.remote.get(path).map(|v| v.as_slice()), Some(content));
    w
}

fn no_violations_plain(w: &PlainWorld) {
    let v = w.faults.violations.borrow();
    assert!(v.is_empty(), "違反契約 {:?}\n{}", *v, w.dump());
}

// =====================================================================
// 雲端消失的二次確認：列表延遲
// =====================================================================

#[test]
fn control_without_the_guard_a_lagging_index_recycles_the_fresh_local_file() {
    let mut w = plain(GuardConfig::OFF);
    w.remote.set_list_lag(1_800);
    w.remote.set_stat_lag(true); // 單點查詢也看不到：執行器動手前的複查幫不上忙
    w.local.user_write("a.txt", b"hello");
    w.round().unwrap(); // 上傳；基準寫好
    assert!(w.remote.contains("a.txt"));
    w.advance(60);
    w.round().unwrap(); // 雲端索引還看不到它 → 決策表：雲端刪了 → 本機進回收
    assert!(
        !w.local.contains("a.txt"),
        "對照組：沒有二次確認時，剛上傳的檔案被當成『雲端刪了』而從本機拿走"
    );
    assert_eq!(w.local.bin().len(), 1);
}

#[test]
fn defense_in_depth_when_only_the_listing_lags_the_executors_recheck_already_saves_the_file() {
    // 只有整批列表延遲、單點查詢是準的：動手前的複查看得到雲端其實有它 → 跳過。
    // （所以守門員要單獨證明有用，得把複查拿掉或讓單點查詢也延遲——見其他測試。）
    let mut w = plain(GuardConfig::OFF);
    w.remote.set_list_lag(1_800);
    w.local.user_write("a.txt", b"hello");
    w.round().unwrap();
    w.advance(60);
    w.round().unwrap();
    assert!(w.local.contains("a.txt"));
    assert!(w.stats.skipped_stale >= 1, "{:?}", w.stats);
}

#[test]
fn with_the_guard_a_lagging_listing_changes_nothing_and_the_file_stays_put() {
    let mut w = plain(CONFIRM_ONLY);
    w.remote.set_list_lag(1_800);
    w.remote.set_stat_lag(true);
    w.local.user_write("a.txt", b"hello");
    w.round().unwrap();
    for _ in 0..20 {
        w.advance(300); // 共 6000 秒，比延遲久
        w.round().unwrap();
        assert!(w.local.contains("a.txt"));
        assert!(w.remote.contains("a.txt"));
        assert!(w.local.bin().is_empty() && w.remote.bin().is_empty());
    }
    assert!(w.stats.held_back > 0, "守門員確實擋過：{:?}", w.stats);
    assert!(w.problems.is_empty());
    // 列表追上之後，一切平靜。
    let before = w.stats.real_actions;
    w.round().unwrap();
    assert_eq!(w.stats.real_actions, before);
    no_violations_plain(&w);
}

#[test]
fn an_overwritten_remote_file_is_protected_too() {
    // 更新（舊版進回收、新版 commit）之後，列表在延遲期間也看不到這個路徑。
    let mut w = synced_plain(CONFIRM_ONLY, "a.txt", b"v1");
    w.remote.set_list_lag(1_800);
    w.remote.set_stat_lag(true);
    w.advance(10_000);
    w.local.user_write("a.txt", b"v2-longer");
    w.round().unwrap(); // 上傳新版（雲端舊版進回收，新版 commit）
    assert_eq!(
        w.remote.get("a.txt").map(|v| v.as_slice()),
        Some(&b"v2-longer"[..])
    );
    for _ in 0..8 {
        w.advance(300);
        w.round().unwrap();
        assert!(w.local.contains("a.txt"), "本機那份不能被拿走");
    }
    no_violations_plain(&w);
}

// =====================================================================
// 雲端消失的二次確認：真的刪了
// =====================================================================

#[test]
fn a_real_remote_delete_is_applied_only_after_it_is_confirmed() {
    let mut w = synced_plain(CONFIRM_ONLY, "a.txt", b"x");
    w.remote.user_delete("a.txt");
    w.round().unwrap(); // 第一次沒看見
    assert!(w.local.contains("a.txt"));
    w.advance(300);
    w.round().unwrap(); // 第二次，但隔太近
    assert!(w.local.contains("a.txt"));
    w.advance(400);
    w.round().unwrap(); // 隔夠了
    assert!(!w.local.contains("a.txt"), "確認之後才進回收");
    assert!(w
        .local
        .bin()
        .iter()
        .any(|r| r.path == "a.txt" && r.bytes == b"x"));
    w.settle(20).unwrap();
    assert!(w.base.is_empty());
    no_violations_plain(&w);
}

#[test]
fn a_remote_delete_that_comes_back_before_confirmation_is_a_non_event() {
    let mut w = synced_plain(CONFIRM_ONLY, "a.txt", b"x");
    let copy = w.remote.get("a.txt").cloned().unwrap();
    w.remote.user_delete("a.txt");
    w.round().unwrap();
    w.advance(700);
    // 雲端又出現（例如使用者從雲端垃圾桶還原）。內容相同、修改時間用現在 → 當成雲端有改動也行，
    // 重點是本機那份沒被拿走。
    w.remote.user_write("a.txt", &copy);
    w.round().unwrap();
    w.advance(700);
    w.round().unwrap();
    assert!(w.local.contains("a.txt"));
    assert!(w.local.bin().is_empty());
}

#[test]
fn an_edit_beats_a_vanished_remote_immediately() {
    let mut w = synced_plain(CONFIRM_ONLY, "a.txt", b"v1");
    w.remote.user_delete("a.txt");
    w.advance(5);
    w.local.user_write("a.txt", b"v2-edited");
    w.round().unwrap();
    assert_eq!(
        w.remote.get("a.txt").map(|v| v.as_slice()),
        Some(&b"v2-edited"[..]),
        "改的贏，不必等"
    );
}

#[test]
fn a_one_off_empty_listing_is_ridden_out_with_few_files() {
    // 3 個檔案（保險絲的最少檔案數是 10，管不到）：雲端 API 成功地回了一次空列表。
    // 執行器動手前的複查關掉（單點查詢本來就是準的，會幫忙擋）：只看守門員這一層。
    let mut w = plain(CONFIRM_ONLY);
    w.skip_precheck = true;
    for p in ["a.txt", "b.txt", "c.txt"] {
        w.local.user_write(p, p.as_bytes());
    }
    w.settle(20).unwrap();
    w.remote.glitch_next_lists(1);
    w.advance(1_000);
    w.round().unwrap();
    for p in ["a.txt", "b.txt", "c.txt"] {
        assert!(w.local.contains(p), "{p} 不該動");
    }
    w.advance(1_000);
    w.round().unwrap(); // 列表正常了
    assert!(w.local.bin().is_empty());
    assert!(w.base.contains_key("a.txt"));
    no_violations_plain(&w);

    // 對照組：沒有二次確認，同樣的一次殘缺列表就讓本機三個檔案全部進回收。
    let mut c = plain(GuardConfig::OFF);
    c.skip_precheck = true;
    for p in ["a.txt", "b.txt", "c.txt"] {
        c.local.user_write(p, p.as_bytes());
    }
    c.settle(20).unwrap();
    c.remote.glitch_next_lists(1);
    c.round().unwrap();
    assert_eq!(c.local.bin().len(), 3, "對照組：全被當成『雲端刪了』");
}

// =====================================================================
// 同名多份
// =====================================================================

#[test]
fn a_duplicate_named_remote_file_blocks_the_path_and_nothing_is_lost() {
    let mut w = synced_plain(GuardConfig::OFF, "a.txt", b"x");
    w.remote.make_duplicate("a.txt");
    let acts = w.stats.real_actions;
    for _ in 0..5 {
        w.advance(700);
        w.round().unwrap();
        assert!(w.local.contains("a.txt"), "不能被讀成『雲端刪了』");
        assert!(w.local.bin().is_empty() && w.remote.bin().is_empty());
        assert_eq!(w.problems.get("a.txt"), Some(&Problem::NameCollision));
    }
    assert_eq!(w.stats.real_actions, acts, "整組原封不動，連基準都不碰");
    // 整理掉重複的之後，恢復正常。
    w.remote.clear_duplicates();
    w.round().unwrap();
    assert!(w.problems.is_empty());
    assert!(w.local.contains("a.txt") && w.remote.contains("a.txt"));
}

#[test]
fn a_duplicate_named_remote_file_is_not_downloaded_or_overwritten_when_new() {
    let mut w = plain(GuardConfig::OFF);
    w.remote.user_write("n.txt", b"one");
    w.remote.make_duplicate("n.txt");
    w.local.user_write("n.txt", b"mine");
    for _ in 0..3 {
        w.round().unwrap();
    }
    assert_eq!(
        w.local.get("n.txt").map(|v| v.as_slice()),
        Some(&b"mine"[..])
    );
    assert_eq!(
        w.remote.get("n.txt").map(|v| v.as_slice()),
        Some(&b"one"[..])
    );
    assert_eq!(w.problems.get("n.txt"), Some(&Problem::NameCollision));
    assert!(w.local.bin().is_empty() && w.remote.bin().is_empty());
}

#[test]
fn a_duplicate_name_on_the_hub_side_never_marks_the_file_deleted() {
    // 樞紐：檔案已移出（本機沒有），雲 A 的這個名字變成同名多份。
    // 不能被讀成『A 刪了』而讓雲 B 的副本進回收。
    let mut w = HubWorld::new(&HubConfig::two_kinds(Retention::IMMEDIATE), 3).with_guard(STD);
    w.local.user_write("p.txt", b"data");
    w.settle(20, true).unwrap();
    assert_eq!(w.hub.state("p.txt"), Some(HubState::MovedOut));
    w.cloud_a.make_duplicate("p.txt");
    for _ in 0..6 {
        w.advance(700);
        w.round(RoundOpts::FULL).unwrap();
        assert_eq!(w.hub.state("p.txt"), Some(HubState::MovedOut));
        assert!(w.cloud_b.contains("p.txt") && w.cloud_b.bin().is_empty());
        assert!(w.cloud_a.bin().is_empty());
    }
    assert_eq!(w.problems_a.get("p.txt"), Some(&Problem::NameCollision));
}

// =====================================================================
// 大小寫／檔案與資料夾同名
// =====================================================================

#[test]
fn case_variants_in_the_cloud_never_land_on_a_case_insensitive_disk() {
    let mut w = plain(GuardConfig::OFF);
    w.local.set_case_insensitive(true);
    w.remote.user_write("Report.txt", b"upper");
    w.remote.user_write("report.txt", b"lower");
    for _ in 0..4 {
        w.advance(700);
        w.round().unwrap();
        assert!(
            w.local.paths().is_empty(),
            "本機一個都不能寫：{:?}",
            w.local.paths()
        );
        assert_eq!(
            w.remote.get("Report.txt").map(|v| v.as_slice()),
            Some(&b"upper"[..])
        );
        assert_eq!(
            w.remote.get("report.txt").map(|v| v.as_slice()),
            Some(&b"lower"[..])
        );
        assert_eq!(w.problems.len(), 2);
        assert!(w.problems.values().all(|p| *p == Problem::NameCollision));
        assert!(w.local.bin().is_empty() && w.remote.bin().is_empty());
    }
    // 使用者整理掉其中一個，剩下的正常同步下來。
    w.remote.user_delete("report.txt");
    w.settle(20).unwrap();
    assert_eq!(
        w.local.get("Report.txt").map(|v| v.as_slice()),
        Some(&b"upper"[..])
    );
    assert!(w.problems.is_empty());
    no_violations_plain(&w);
}

#[test]
fn a_cloud_file_that_differs_only_by_case_from_a_local_file_waits() {
    let mut w = plain(GuardConfig::OFF);
    w.local.set_case_insensitive(true);
    w.local.user_write("Foo.txt", b"mine");
    w.remote.user_write("foo.txt", b"theirs");
    for _ in 0..3 {
        w.round().unwrap();
    }
    assert_eq!(
        w.local.get("Foo.txt").map(|v| v.as_slice()),
        Some(&b"mine"[..])
    );
    assert!(!w.local.contains("foo.txt"));
    assert!(
        !w.remote.contains("Foo.txt"),
        "也不能把本機的上傳去蓋雲端那個"
    );
    assert_eq!(w.problems.len(), 2);
}

#[test]
fn control_a_case_insensitive_disk_really_does_refuse_the_second_variant() {
    // 證明上面的假磁碟真的會擠：直接叫它寫第二個只差大小寫的檔案，會被拒絕（不會悄悄蓋掉）。
    use sync_core::store::{StagingId, Store, StoreError};
    let mut w = plain(GuardConfig::OFF);
    w.local.set_case_insensitive(true);
    w.local.user_write("Foo.txt", b"first");
    let id = StagingId::from_serial(1);
    w.local.stage(&id, b"second", 1).unwrap();
    assert_eq!(
        w.local.commit(&id, "foo.txt"),
        Err(StoreError::AlreadyExists)
    );
    assert!(w.local.stat("FOO.TXT").unwrap().is_some());
}

#[test]
fn a_file_and_a_folder_with_the_same_name_wait() {
    let mut w = plain(GuardConfig::OFF);
    w.local.user_write("a", b"file");
    w.remote.user_write("a/b", b"inside");
    for _ in 0..3 {
        w.round().unwrap();
    }
    assert_eq!(w.local.paths(), vec!["a".to_string()]);
    assert_eq!(w.remote.paths(), vec!["a/b".to_string()]);
    assert_eq!(w.problems.len(), 2);
}

// =====================================================================
// 檔名
// =====================================================================

#[test]
fn names_windows_cannot_create_are_reported_not_written() {
    let mut w = plain(GuardConfig::OFF);
    for p in [
        "ok.txt",
        "dir/NUL.txt",
        "a:b",
        "../evil",
        "trail.",
        "tab\there",
    ] {
        w.remote.user_write(p, p.as_bytes());
    }
    for _ in 0..3 {
        w.round().unwrap();
    }
    assert_eq!(w.local.paths(), vec!["ok.txt".to_string()]);
    assert_eq!(
        w.problems.get("dir/NUL.txt"),
        Some(&Problem::BadLocalName(BadName::ReservedDeviceName))
    );
    assert_eq!(
        w.problems.get("../evil"),
        Some(&Problem::BadLocalName(BadName::DotComponent))
    );
    assert_eq!(
        w.problems.get("a:b"),
        Some(&Problem::BadLocalName(BadName::InvalidChar(':')))
    );
    assert_eq!(w.problems.len(), 5);
    assert!(w.remote.bin().is_empty(), "雲端那邊一個位元組都不動");
}

#[test]
fn a_path_too_long_for_the_root_is_reported() {
    let long = format!("{}/{}", "d".repeat(125), "f".repeat(125));
    for (root, ok) in [(7usize, true), (8, false)] {
        let mut w = plain(GuardConfig {
            plan: sync_core::sync::round::PlanConfig {
                local_root_len: root,
            },
            ..GuardConfig::OFF
        });
        w.remote.user_write(&long, b"x");
        w.round().unwrap();
        assert_eq!(w.local.contains(&long), ok, "root={root}");
        if !ok {
            assert_eq!(
                w.problems.get(&long),
                Some(&Problem::BadLocalName(BadName::TooLong))
            );
        }
    }
}

// =====================================================================
// 大量變動保險絲
// =====================================================================

fn twelve(guard: GuardConfig, cfg: &PlainConfig) -> PlainWorld {
    let mut w = PlainWorld::new(cfg, 11).with_guard(guard);
    for i in 0..12 {
        w.local
            .user_write(&format!("f{i:02}.txt"), format!("content-{i}").as_bytes());
    }
    w.settle(40).unwrap();
    assert_eq!(w.remote.paths().len(), 12);
    w
}

#[test]
fn an_emptied_local_folder_halts_the_round_instead_of_recycling_the_cloud() {
    let mut w = twelve(BREAKER_ONLY, &md5_cfg());
    // 外接硬碟沒接好，同步根目錄成了空的（掃描「成功」，只是什麼都沒有）。
    for p in w.local.paths() {
        w.local.user_delete(&p);
    }
    w.round().unwrap();
    assert_eq!(w.stats.halted, 1);
    assert_eq!(w.remote.paths().len(), 12, "雲端一個都沒動");
    assert!(w.remote.bin().is_empty());
    // 硬碟接回來了（內容回到原位），下一輪一切如常。
    w.advance(10);
    for i in 0..12 {
        // 使用者把檔案放回去（內容相同；修改時間因此是新的，所以會被當成有改動重新對一次）。
        w.local
            .user_write(&format!("f{i:02}.txt"), format!("content-{i}").as_bytes());
    }
    w.settle(40).unwrap();
    assert!(w.remote.bin().len() <= 12);
    assert_eq!(w.remote.paths().len(), 12);
    assert!(w.problems.is_empty());
}

#[test]
fn control_without_the_breaker_the_same_wipe_recycles_all_twelve() {
    let mut w = twelve(GuardConfig::OFF, &md5_cfg());
    for p in w.local.paths() {
        w.local.user_delete(&p);
    }
    w.round().unwrap();
    assert_eq!(w.stats.halted, 0);
    assert!(w.remote.paths().is_empty());
    assert_eq!(w.remote.bin().len(), 12, "進了回收（沒丟），但整批都動了");
}

#[test]
fn once_the_user_confirms_a_real_mass_delete_goes_through_in_one_round() {
    let mut w = twelve(BREAKER_ONLY, &md5_cfg());
    for p in w.local.paths() {
        w.local.user_delete(&p);
    }
    w.round().unwrap();
    assert_eq!(w.stats.halted, 1);
    w.guard.approve_next_round();
    w.round().unwrap();
    assert!(w.remote.paths().is_empty());
    assert_eq!(w.remote.bin().len(), 12);
    // 批准只用一次：之後沒有東西可跳了（基準已清）。
    w.settle(20).unwrap();
    assert_eq!(w.stats.halted, 1);
    no_violations_plain(&w);
}

#[test]
fn a_timezone_shift_on_hashless_files_halts_instead_of_resyncing_everything() {
    let mut w = twelve(BREAKER_ONLY, &no_hash_cfg());
    w.advance(7_200);
    for p in w.remote.paths() {
        w.remote.user_touch(&p); // 雲端所有檔案的修改時間都變了，內容沒變
    }
    w.round().unwrap();
    assert_eq!(w.stats.halted, 1, "{:?}", w.stats);
    assert!(w.local.bin().is_empty());

    // 對照組：沒有保險絲，12 個檔案全部被當成『雲端更新』而重新下載（本機舊版進回收）。
    let mut c = twelve(GuardConfig::OFF, &no_hash_cfg());
    c.advance(7_200);
    for p in c.remote.paths() {
        c.remote.user_touch(&p);
    }
    c.round().unwrap();
    assert_eq!(c.local.bin().len(), 12);
}

#[test]
fn a_dozen_ordinary_edits_do_not_trip_the_breaker() {
    let mut w = twelve(BREAKER_ONLY, &md5_cfg());
    w.advance(100);
    for i in 0..5 {
        w.local.user_write(&format!("f{i:02}.txt"), b"edited!");
    }
    w.round().unwrap();
    assert_eq!(w.stats.halted, 0);
    assert!(w.remote.get("f00.txt").is_some_and(|b| b == b"edited!"));
}

// =====================================================================
// 樞紐：二次確認擋住連鎖
// =====================================================================

fn ferry(guard: GuardConfig) -> HubWorld {
    HubWorld::new(&HubConfig::two_kinds(Retention::IMMEDIATE), 5).with_guard(guard)
}

fn put_and_move_out(w: &mut HubWorld, paths: &[&str]) {
    for p in paths {
        w.local.user_write(p, p.as_bytes());
    }
    w.settle(30, true).unwrap();
    for p in paths {
        assert_eq!(w.hub.state(p), Some(HubState::MovedOut), "{p}");
        assert!(!w.local.contains(p));
        assert!(w.cloud_a.contains(p) && w.cloud_b.contains(p));
    }
}

fn all_bins_empty(w: &HubWorld) -> bool {
    w.local.bin().is_empty() && w.cloud_a.bin().is_empty() && w.cloud_b.bin().is_empty()
}

#[test]
fn control_a_glitchy_listing_of_one_cloud_cascades_to_the_other_cloud_without_the_guard() {
    // 執行器動手前的複查關掉（單點查詢本來是準的，會幫忙擋）：只看守門員這一層。
    let mut w = ferry(GuardConfig::OFF);
    w.skip_precheck = true;
    put_and_move_out(&mut w, &["a.txt", "b.txt", "c.txt"]);
    // 雲 A 連兩輪「成功地」回空列表 → 「A 刪了」→ 樞紐記已刪除 → 雲 B 的副本也進回收。
    w.cloud_a.glitch_next_lists(2);
    w.round(RoundOpts::FULL).unwrap();
    w.round(RoundOpts::FULL).unwrap();
    assert!(
        w.cloud_b.paths().is_empty(),
        "對照組：連鎖到另一朵雲 {:?}",
        w.cloud_b.paths()
    );
    assert_eq!(w.cloud_b.bin().len(), 3);
}

#[test]
fn a_glitchy_listing_of_one_cloud_changes_nothing_with_the_guard() {
    for skip_precheck in [false, true] {
        let mut w = ferry(CONFIRM_ONLY);
        w.skip_precheck = skip_precheck;
        put_and_move_out(&mut w, &["a.txt", "b.txt", "c.txt"]);
        // 同樣的情境：兩輪殘缺列表，但相隔不到確認所需的 10 分鐘。
        w.cloud_a.glitch_next_lists(2);
        w.round(RoundOpts::FULL).unwrap();
        w.advance(60);
        w.round(RoundOpts::FULL).unwrap();
        for p in ["a.txt", "b.txt", "c.txt"] {
            assert!(w.cloud_b.contains(p), "{p} skip_precheck={skip_precheck}");
            assert_eq!(w.hub.state(p), Some(HubState::MovedOut), "{p}");
        }
        assert!(all_bins_empty(&w));
        // 列表恢復，什麼事都沒發生過。
        w.advance(700);
        w.settle(30, true).unwrap();
        for p in ["a.txt", "b.txt", "c.txt"] {
            assert!(w.cloud_a.contains(p) && w.cloud_b.contains(p));
            assert_eq!(w.hub.state(p), Some(HubState::MovedOut));
        }
        assert!(all_bins_empty(&w));
    }
}

#[test]
fn known_limit_a_glitch_that_outlasts_the_confirmation_window_is_believed() {
    // 照實記錄：二次確認擋的是「短暫」的假象。雲端若連續兩次、隔了 10 分鐘以上都回殘缺列表，
    // 就會被當成真的（檔案夠多時由保險絲接手；很少時只能靠回收區保住資料——東西仍在 B 的回收區）。
    let mut w = ferry(CONFIRM_ONLY);
    w.skip_precheck = true;
    put_and_move_out(&mut w, &["a.txt"]);
    w.cloud_a.glitch_next_lists(3);
    w.round(RoundOpts::FULL).unwrap();
    w.advance(700);
    w.round(RoundOpts::FULL).unwrap(); // 第二次確認 → 清基準、記已刪除
    w.advance(700);
    w.round(RoundOpts::FULL).unwrap(); // 雲 B 的副本進回收
    assert!(!w.cloud_b.contains("a.txt"));
    assert_eq!(w.cloud_b.bin().len(), 1, "沒丟，在回收區");
}

#[test]
fn the_breaker_also_stops_the_cascade_for_a_big_folder() {
    // 12 個檔案：雲 A 一次殘缺的空列表 → 保險絲跳（雲 A 這一側消失 100%）。
    let names: Vec<String> = (0..12).map(|i| format!("f{i:02}.txt")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut w = ferry(BREAKER_ONLY);
    w.skip_precheck = true;
    put_and_move_out(&mut w, &refs);
    w.cloud_a.glitch_next_lists(2);
    w.round(RoundOpts::FULL).unwrap();
    w.round(RoundOpts::FULL).unwrap();
    assert!(w.stats.halted >= 2);
    assert_eq!(w.cloud_b.paths().len(), 12);
    assert!(w.cloud_b.bin().is_empty());
    // 對照組：保險絲也關掉，同樣的兩輪讓雲 B 的 12 個副本全進回收。
    let mut c = ferry(GuardConfig::OFF);
    c.skip_precheck = true;
    put_and_move_out(&mut c, &refs);
    c.cloud_a.glitch_next_lists(2);
    c.round(RoundOpts::FULL).unwrap();
    c.round(RoundOpts::FULL).unwrap();
    assert_eq!(c.cloud_b.bin().len(), 12);
}

#[test]
fn control_a_lagging_listing_on_one_cloud_cascades_to_the_other_cloud_without_the_guard() {
    // 只有雲 A（例如 Google 共用雲端硬碟）的列表延遲半小時，雲 B 正常。
    let mut w = ferry(GuardConfig::OFF);
    w.skip_precheck = true; // 只看守門員這一層
    w.cloud_a.set_list_lag(1_800);
    w.local.user_write("p.txt", b"payload");
    for _ in 0..6 {
        w.advance(300);
        w.round(RoundOpts::FULL).unwrap();
    }
    // 樞紐那份先被當成『A 刪了』進回收，接著雲 B 的副本也被連鎖進回收。
    assert!(!w.local.bin().is_empty());
    assert!(!w.cloud_b.bin().is_empty(), "對照組\n{}", w.dump());
}

#[test]
fn with_the_guard_a_lagging_listing_on_one_cloud_cascades_nowhere() {
    for skip_precheck in [false, true] {
        let mut w = ferry(CONFIRM_ONLY);
        w.skip_precheck = skip_precheck;
        w.cloud_a.set_list_lag(1_800);
        w.local.user_write("p.txt", b"payload");
        for _ in 0..30 {
            w.advance(300);
            w.round(RoundOpts::FULL).unwrap();
            assert!(
                all_bins_empty(&w),
                "skip_precheck={skip_precheck}\n{}",
                w.dump()
            );
        }
        assert_eq!(w.hub.state("p.txt"), Some(HubState::MovedOut));
        assert!(w.cloud_a.contains("p.txt") && w.cloud_b.contains("p.txt"));
        assert_eq!(w.local.released.len(), 1);
    }
}

#[test]
fn a_ferry_survives_an_index_that_lags_for_single_lookups_too() {
    // 渡船模式（保留期 0）：上傳、驗證、馬上移出；兩朵雲的索引（列表和單點查詢）都延遲半小時。
    let mut w = ferry(CONFIRM_ONLY);
    for c in [&mut w.cloud_a, &mut w.cloud_b] {
        c.set_list_lag(1_800);
        c.set_stat_lag(true);
    }
    w.local.user_write("p.txt", b"payload");
    for _ in 0..30 {
        w.advance(300);
        w.round(RoundOpts::FULL).unwrap();
        assert!(all_bins_empty(&w), "{}", w.dump());
    }
    assert_eq!(w.hub.state("p.txt"), Some(HubState::MovedOut));
    assert!(w.cloud_a.contains("p.txt") && w.cloud_b.contains("p.txt"));
    assert!(!w.local.contains("p.txt"));
    assert_eq!(w.local.released.len(), 1);
}

#[test]
fn control_the_write_grace_is_what_protects_a_ferry_during_lag() {
    // 同樣的情境，但寫入寬限期設成 0（只剩『2 次、隔 10 分鐘』）：延遲比 10 分鐘長，
    // 兩次『沒看見』湊得滿 → 剛上傳的檔案被當成『雲端刪了』，樞紐那份被進回收。
    let no_grace = GuardConfig {
        confirm: ConfirmPolicy {
            write_grace_secs: 0,
            ..ConfirmPolicy::DEFAULT
        },
        breaker: None,
        ..GuardConfig::standard(0)
    };
    let mut w = ferry(no_grace);
    for c in [&mut w.cloud_a, &mut w.cloud_b] {
        c.set_list_lag(1_800);
        c.set_stat_lag(true);
    }
    w.local.user_write("p.txt", b"payload");
    for _ in 0..30 {
        w.advance(300);
        w.round(RoundOpts::FULL).unwrap();
    }
    assert!(
        !all_bins_empty(&w),
        "對照組：沒有寫入寬限期，列表延遲造成了回收\n{}",
        w.dump()
    );
}

// 保險絲預設值本身也要有人看守：改了預設值，這裡會紅，提醒要連同規劃書一起改。
#[test]
fn the_default_thresholds_are_the_documented_ones() {
    assert_eq!(
        BreakerLimits::DEFAULT,
        BreakerLimits {
            max_vanished_pct: 50,
            trip_if_all_changed: true,
            min_files: 10
        }
    );
    assert_eq!(
        ConfirmPolicy::DEFAULT,
        ConfirmPolicy {
            rounds: 2,
            min_gap_secs: 600,
            write_grace_secs: 3_600
        }
    );
}

#[allow(dead_code)]
fn _store_type_is_used(_: &FakeStore) {}
