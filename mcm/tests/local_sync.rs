//! 兩個真資料夾互相同步的端到端測試（產品程式碼＋真檔案系統）。

mod common;

use common::*;
use mcm::engine::{ItemOutcome, RoundReport};
use sync_core::sync::decision::{Action, Problem};

fn done(rep: &RoundReport, path: &str) -> Option<Action> {
    rep.items
        .iter()
        .find(|i| i.path == path && i.outcome == ItemOutcome::Done)
        .map(|i| i.action.clone())
}

#[test]
fn the_first_sync_copies_new_files_both_ways_and_then_goes_quiet() {
    let fx = Fixture::new();
    fx.write("A", "only-a.txt", b"from A");
    fx.write("A", "dir/deep/a2.txt", b"deep A");
    fx.write("B", "only-b.txt", b"from B");
    let mut s = fx.session();
    let reps = s.run(true, 5).unwrap();
    assert_eq!(reps.len(), 2, "第一輪做事，第二輪確認安靜");
    assert_eq!(done(&reps[0], "only-a.txt"), Some(Action::UploadNew));
    assert_eq!(done(&reps[0], "only-b.txt"), Some(Action::DownloadNew));
    assert_eq!(reps[1].real_actions(), 0);
    for side in ["A", "B"] {
        assert_eq!(fx.read(side, "only-a.txt").unwrap(), b"from A");
        assert_eq!(fx.read(side, "only-b.txt").unwrap(), b"from B");
        assert_eq!(fx.read(side, "dir/deep/a2.txt").unwrap(), b"deep A");
    }
    assert_eq!(live(&fx.a), live(&fx.b));
    assert_eq!(s.state.baselines().len(), 3);
    assert_eq!(s.state.open_intent_count(), 0);
    assert!(recycled_contents(&fx.a).is_empty() && recycled_contents(&fx.b).is_empty());
}

#[test]
fn the_destination_keeps_the_sources_modification_time() {
    let fx = Fixture::new();
    fx.write("A", "x.txt", b"hello");
    fx.set_mtime("A", "x.txt", 1_600_000_000);
    fx.session().run(true, 3).unwrap();
    let m = std::fs::metadata(fx.b.join("x.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        m.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        1_600_000_000
    );
}

#[test]
fn an_edit_propagates_and_the_old_version_is_kept_in_the_recycle_area() {
    let fx = Fixture::new();
    fx.write("A", "doc.txt", b"version 1");
    let mut s = fx.session();
    s.run(true, 3).unwrap();
    fx.write("A", "doc.txt", b"version 2 is longer");
    let reps = s.run(true, 3).unwrap();
    assert_eq!(
        done(&reps[0], "doc.txt"),
        Some(Action::UploadLocalKeepRemoteOld)
    );
    assert_eq!(fx.read("B", "doc.txt").unwrap(), b"version 2 is longer");
    assert_eq!(
        recycled_contents(&fx.b),
        [b"version 1".to_vec()].into_iter().collect(),
        "B 側被覆蓋掉的舊版在 B 的回收區"
    );
    assert!(recycled_contents(&fx.a).is_empty());
}

#[test]
fn an_edit_with_the_same_size_in_the_same_second_is_still_noticed() {
    let fx = Fixture::new();
    fx.write("A", "x.txt", b"aaaa");
    let mut s = fx.session();
    s.run(true, 3).unwrap();
    // 同大小、剛剛才改（快取不信任剛改的檔案）；把修改時間設成跟基準一樣，逼出「只有雜湊分得出來」。
    let before = std::fs::metadata(fx.a.join("x.txt"))
        .unwrap()
        .modified()
        .unwrap();
    fx.write("A", "x.txt", b"bbbb");
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(fx.a.join("x.txt"))
        .unwrap();
    f.set_modified(before).unwrap();
    drop(f);
    s.run(true, 3).unwrap();
    assert_eq!(fx.read("B", "x.txt").unwrap(), b"bbbb");
}

#[test]
fn a_deletion_moves_the_other_copy_to_the_recycle_area_never_deleting_it() {
    let fx = Fixture::new();
    fx.write("A", "gone.txt", b"keep me somewhere");
    fx.write("A", "stay.txt", b"stay");
    let mut s = fx.session();
    s.run(true, 3).unwrap();
    fx.remove("A", "gone.txt");
    let reps = s.run(true, 3).unwrap();
    assert_eq!(done(&reps[0], "gone.txt"), Some(Action::RecycleRemote));
    assert!(!fx.exists("B", "gone.txt"));
    assert_eq!(
        recycled_contents(&fx.b),
        [b"keep me somewhere".to_vec()].into_iter().collect()
    );
    assert!(fx.exists("B", "stay.txt") && fx.exists("A", "stay.txt"));
    assert!(!s.state.baselines().contains_key("gone.txt"));
}

#[test]
fn a_file_changed_on_one_side_and_deleted_on_the_other_comes_back() {
    let fx = Fixture::new();
    fx.write("A", "x.txt", b"original");
    let mut s = fx.session();
    s.run(true, 3).unwrap();
    fx.remove("A", "x.txt");
    fx.write("B", "x.txt", b"edited on B");
    let reps = s.run(true, 3).unwrap();
    assert_eq!(
        done(&reps[0], "x.txt"),
        Some(Action::RedownloadRemoteOverDelete)
    );
    assert_eq!(fx.read("A", "x.txt").unwrap(), b"edited on B");
}

#[test]
fn a_conflict_is_reported_and_neither_side_is_touched() {
    let fx = Fixture::new();
    fx.write("A", "c.txt", b"base");
    let mut s = fx.session();
    s.run(true, 3).unwrap();
    fx.write("A", "c.txt", b"A's edit");
    fx.write("B", "c.txt", b"B's edit!");
    let reps = s.run(true, 3).unwrap();
    assert_eq!(reps.len(), 1, "只剩問題＝沒有真動作＝這輪就收斂");
    assert_eq!(
        reps[0].problems.get("c.txt"),
        Some(&Problem::BothChangedDiffer)
    );
    assert_eq!(fx.read("A", "c.txt").unwrap(), b"A's edit");
    assert_eq!(fx.read("B", "c.txt").unwrap(), b"B's edit!");
    assert!(recycled_contents(&fx.a).is_empty() && recycled_contents(&fx.b).is_empty());
}

#[test]
fn a_preview_changes_nothing_on_disk_or_in_the_state_files() {
    let fx = Fixture::new();
    fx.write("A", "a.txt", b"1");
    fx.write("B", "b.txt", b"2");
    let before_a = files(&fx.a, true);
    let before_b = files(&fx.b, true);
    let mut s = fx.session();
    let reps = s.run(false, 5).unwrap();
    assert_eq!(reps.len(), 1);
    assert!(!reps[0].applied);
    assert_eq!(reps[0].items.len(), 2);
    assert!(reps[0]
        .items
        .iter()
        .all(|i| i.outcome == ItemOutcome::Planned));
    assert_eq!(files(&fx.a, true), before_a);
    assert_eq!(files(&fx.b, true), before_b);
    assert!(s.state.baselines().is_empty());
    assert_eq!(
        std::fs::read_to_string(fx.state.join("baseline.log")).unwrap(),
        ""
    );
    assert_eq!(
        std::fs::read_to_string(fx.state.join("intents.log")).unwrap(),
        ""
    );
}

#[test]
fn identical_files_on_both_sides_are_paired_without_copying() {
    let fx = Fixture::new();
    fx.write("A", "same.txt", b"identical");
    fx.write("B", "same.txt", b"identical");
    fx.set_mtime("A", "same.txt", 1_500_000_000);
    fx.set_mtime("B", "same.txt", 1_500_099_999);
    let mut s = fx.session();
    let reps = s.run(true, 3).unwrap();
    assert_eq!(done(&reps[0], "same.txt"), Some(Action::PairSetBaseline));
    assert!(recycled_contents(&fx.a).is_empty() && recycled_contents(&fx.b).is_empty());
}

#[test]
fn different_files_with_the_same_name_and_no_baseline_are_a_reported_problem() {
    let fx = Fixture::new();
    fx.write("A", "x.txt", b"one");
    fx.write("B", "x.txt", b"two");
    let reps = fx.session().run(true, 3).unwrap();
    assert_eq!(
        reps[0].problems.get("x.txt"),
        Some(&Problem::NoBaselineDiffer)
    );
    assert_eq!(fx.read("A", "x.txt").unwrap(), b"one");
    assert_eq!(fx.read("B", "x.txt").unwrap(), b"two");
}

#[test]
fn names_windows_cannot_create_are_not_downloaded_but_are_reported() {
    let fx = Fixture::new();
    fx.write("B", "con.txt", b"reserved device name");
    fx.write("B", "fine.txt", b"fine");
    let reps = fx.session().run(true, 3).unwrap();
    assert!(matches!(
        reps[0].problems.get("con.txt"),
        Some(Problem::BadLocalName(_))
    ));
    assert!(!fx.exists("A", "con.txt"));
    assert!(fx.exists("A", "fine.txt"));
}

#[test]
fn names_that_differ_only_by_case_are_blocked_as_a_collision() {
    let fx = Fixture::new();
    fx.write("A", "Report.txt", b"upper");
    fx.write("B", "report.txt", b"lower");
    // 先前的 Linux 檔案系統分大小寫，兩個都存在；Windows 上會擠在一起——整組原封不動。
    let reps = fx.session().run(true, 3).unwrap();
    assert_eq!(
        reps[0].problems.get("Report.txt"),
        Some(&Problem::NameCollision)
    );
    assert_eq!(
        reps[0].problems.get("report.txt"),
        Some(&Problem::NameCollision)
    );
    assert_eq!(fx.read("A", "Report.txt").unwrap(), b"upper");
    assert_eq!(fx.read("B", "report.txt").unwrap(), b"lower");
    assert!(!fx.exists("A", "report.txt") && !fx.exists("B", "Report.txt"));
}

#[test]
fn the_breaker_stops_a_round_when_most_files_vanish_and_waits_for_approval() {
    let fx = Fixture::new();
    for i in 0..12 {
        fx.write(
            "A",
            &format!("f{i:02}.txt"),
            format!("content {i}").as_bytes(),
        );
    }
    let mut s = fx.session();
    s.run(true, 3).unwrap();
    // 外接硬碟沒接上、或誤刪：A 一次少了 9 個（12 個裡的 75%）。
    for i in 0..9 {
        fx.remove("A", &format!("f{i:02}.txt"));
    }
    let reps = s.run(true, 3).unwrap();
    assert_eq!(reps.len(), 1);
    assert!(!reps[0].halted.is_empty(), "保險絲該跳");
    for i in 0..12 {
        assert!(
            fx.exists("B", &format!("f{i:02}.txt")),
            "B 側一個都不能動：f{i}"
        );
    }
    // 使用者看過、確認那是真的：放行下一輪。
    s.guard.approve_next_round();
    let reps = s.run(true, 3).unwrap();
    assert!(reps[0].halted.is_empty());
    for i in 0..9 {
        assert!(!fx.exists("B", &format!("f{i:02}.txt")));
    }
    assert_eq!(recycled_contents(&fx.b).len(), 9, "進了回收區，沒有消失");
}

#[test]
fn a_missing_root_aborts_the_round_and_touches_nothing() {
    let fx = Fixture::new();
    fx.write("A", "a.txt", b"1");
    fx.write("B", "b.txt", b"2");
    let mut s = fx.session();
    s.run(true, 3).unwrap();
    // A 的資料夾整個不見了（磁碟拔掉）。
    std::fs::remove_dir_all(&fx.a).unwrap();
    let reps = s.run(true, 3).unwrap();
    assert!(reps[0].aborted.is_some());
    assert_eq!(reps[0].real_actions(), 0);
    assert!(
        fx.exists("B", "a.txt") && fx.exists("B", "b.txt"),
        "B 不能因為 A 讀不到就被當成『A 刪光了』"
    );
    assert!(recycled_contents(&fx.b).is_empty());
}

#[test]
fn ignored_paths_are_neither_copied_nor_counted() {
    use mcm::ignore::IgnoreRules;
    use mcm::localfs::LocalStore;
    use sync_core::model::HashKind;
    let fx = Fixture::new();
    fx.write("A", "keep.txt", b"1");
    fx.write("A", "junk.tmp", b"2");
    fx.write("A", "build/out.bin", b"3");
    fx.write("A", "Thumbs.db", b"4");
    let rules = || IgnoreRules::new(&["*.tmp", "build/"]);
    let mk = |side: &str, label: &str| {
        Box::new(
            LocalStore::new(
                label,
                fx.root(side).to_path_buf(),
                vec![HashKind::Md5],
                rules(),
            )
            .unwrap(),
        ) as Box<dyn mcm::backend::Backend>
    };
    let mut s = fx.session_with(
        mk("A", "A"),
        mk("B", "B"),
        mcm::engine::local_guard(0),
        std::rc::Rc::new(mcm::engine::NoProbe),
        ManualClock::new(1_000_000),
    );
    s.run(true, 3).unwrap();
    assert_eq!(live(&fx.b).keys().collect::<Vec<_>>(), vec!["keep.txt"]);
}

#[test]
fn a_large_file_streams_through_intact() {
    let fx = Fixture::new();
    let big: Vec<u8> = (0..6_000_000u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
        .collect();
    fx.write("A", "big.bin", &big);
    let reps = fx.session().run(true, 3).unwrap();
    assert_eq!(done(&reps[0], "big.bin"), Some(Action::UploadNew));
    assert_eq!(fx.read("B", "big.bin").unwrap(), big);
}

#[test]
fn an_empty_file_and_unicode_names_sync() {
    let fx = Fixture::new();
    fx.write("A", "空.txt", b"");
    fx.write("A", "資料夾/子 資料夾/檔案 (1).txt", "內容".as_bytes());
    fx.session().run(true, 3).unwrap();
    assert_eq!(fx.read("B", "空.txt").unwrap(), b"");
    assert_eq!(
        fx.read("B", "資料夾/子 資料夾/檔案 (1).txt").unwrap(),
        "內容".as_bytes()
    );
}

#[test]
fn a_second_session_on_the_same_state_picks_up_where_the_first_left_off() {
    let fx = Fixture::new();
    fx.write("A", "a.txt", b"1");
    fx.session().run(true, 3).unwrap();
    fx.write("A", "a.txt", b"2 changed");
    // 重開（新的 Session、新的 State），基準是從磁碟讀回來的。
    let reps = fx.session().run(true, 3).unwrap();
    assert_eq!(
        done(&reps[0], "a.txt"),
        Some(Action::UploadLocalKeepRemoteOld)
    );
    assert_eq!(fx.read("B", "a.txt").unwrap(), b"2 changed");
}
