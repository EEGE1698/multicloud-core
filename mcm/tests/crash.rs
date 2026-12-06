//! 斷電壓力測試：在每一個「會改動東西的步驟」各崩潰一次，重開、重新同步，檢查
//! 1. 沒有任何內容遺失（每一份開始時存在的內容，結束時仍在某一側的正式路徑或回收區）；
//! 2. 結果和「從頭到尾沒崩潰」的那一次完全相同；
//! 3. 沒有殘留的暫存檔、沒結案的傳輸意圖。
//!
//! 崩潰＝探針回報程序死了，然後整個執行器被丟掉，從磁碟上的狀態重新開始（跟真的被殺掉再重開一樣）。
//! 傳輸寫到一半崩潰，暫存檔留著半份內容；放上正式路徑到一半崩潰，正式路徑與暫存名同時指向同一份內容。

mod common;

use common::faulty::{Faults, FaultyBackend};
use common::{files, live, set_mtime, write, Fixture, ManualClock};
use mcm::engine::{local_guard, Halt, RoundReport, Session};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

const T0: u64 = 1_700_000_000;

type Live = BTreeMap<String, Vec<u8>>;

fn session(f: &Fixture, faults: &Rc<Faults>) -> Session {
    let destroyed = Rc::new(RefCell::new(Vec::new()));
    let a = FaultyBackend::new(f.store("A", "A"), faults.clone(), destroyed.clone());
    let b = FaultyBackend::new(f.store("B", "B"), faults.clone(), destroyed);
    f.session_with(
        Box::new(a),
        Box::new(b),
        local_guard(0),
        faults.clone(),
        ManualClock::new(1_000_000),
    )
}

fn p(i: usize) -> String {
    match i % 3 {
        0 => format!("f{i}.txt"),
        1 => format!("d1/f{i}.txt"),
        _ => format!("d2/deep/f{i}.txt"),
    }
}

/// 12 個檔案已經同步好、基準也記下了。
fn baseline(f: &Fixture) {
    for i in 0..12 {
        write(&f.a, &p(i), format!("base content {i}").as_bytes());
        set_mtime(&f.a, &p(i), T0 + i as u64);
    }
    let faults = Faults::new(0);
    let mut s = session(f, &faults);
    let reps = s.run(true, 4).unwrap();
    assert_eq!(reps.last().unwrap().real_actions(), 0);
    assert_eq!(live(&f.a), live(&f.b));
    assert_eq!(live(&f.a).len(), 12);
}

/// 使用者在兩邊動手：涵蓋每一種動作（新增、更新、補回、放進回收、衝突、兩邊剛好一樣）。
fn edits(f: &Fixture) {
    let t = T0 + 1_000;
    f.write("A", &p(1), b"A changed 1, longer than before");
    f.set_mtime("A", &p(1), t); // A→B 更新
    f.remove("A", &p(2)); // B 的放進 B 的回收區
    f.write("B", &p(3), b"B changed 3");
    f.set_mtime("B", &p(3), t + 1); // B→A 更新
    f.remove("B", &p(4)); // A 的放進 A 的回收區
    f.write("A", &p(5), b"A conflict 5");
    f.set_mtime("A", &p(5), t + 2);
    f.write("B", &p(5), b"B conflict 5 (different)");
    f.set_mtime("B", &p(5), t + 3); // 衝突：兩邊都不動
    f.write("A", &p(6), b"A edits 6");
    f.set_mtime("A", &p(6), t + 4);
    f.remove("B", &p(6)); // A 改、B 刪：補回 B
    f.write("B", &p(7), b"B edits 7");
    f.set_mtime("B", &p(7), t + 5);
    f.remove("A", &p(7)); // B 改、A 刪：補回 A
    f.write("A", "new_a.txt", b"brand new on A");
    f.write("B", "sub/new_b.txt", b"brand new on B");
    f.write("A", "same.txt", b"created twice, same bytes");
    f.write("B", "same.txt", b"created twice, same bytes");
}

fn all_contents(f: &Fixture) -> BTreeSet<Vec<u8>> {
    let mut s = BTreeSet::new();
    for root in [&f.a, &f.b] {
        s.extend(files(root, true).into_values());
    }
    s
}

fn staging_names(root: &Path) -> Vec<String> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".mc-staging-"))
        .collect()
}

struct Reference {
    a: Live,
    b: Live,
    steps: u64,
}

/// 沒有崩潰的完整一次：結果當作標準答案，順便數出一共有幾個會改動東西的步驟。
fn reference() -> Reference {
    let f = Fixture::new();
    baseline(&f);
    edits(&f);
    let faults = Faults::new(1);
    let mut s = session(&f, &faults);
    let reps = s.run(true, 6).unwrap();
    assert_eq!(reps.last().unwrap().real_actions(), 0);
    let (a, b) = (live(&f.a), live(&f.b));

    // 確認這個情境真的做到了每一種動作。
    assert_eq!(b[&p(1)], b"A changed 1, longer than before");
    assert!(!a.contains_key(&p(2)) && !b.contains_key(&p(2)));
    assert_eq!(a[&p(3)], b"B changed 3");
    assert!(!a.contains_key(&p(4)) && !b.contains_key(&p(4)));
    assert_eq!(a[&p(5)], b"A conflict 5", "衝突兩邊都不動");
    assert_eq!(b[&p(5)], b"B conflict 5 (different)");
    assert_eq!(b[&p(6)], b"A edits 6");
    assert_eq!(a[&p(7)], b"B edits 7");
    assert_eq!(a["sub/new_b.txt"], b"brand new on B");
    assert_eq!(b["new_a.txt"], b"brand new on A");
    assert_eq!(a["same.txt"], b["same.txt"]);
    assert_eq!(reps[0].problems.len(), 1, "只有那一個衝突");
    Reference {
        a,
        b,
        steps: faults.steps.get(),
    }
}

fn verify(
    f: &Fixture,
    s: &Session,
    reps: &[RoundReport],
    before: &BTreeSet<Vec<u8>>,
    want: &Reference,
    ctx: &str,
) {
    let last = reps.last().unwrap();
    assert!(
        last.aborted.is_none() && last.halted.is_empty(),
        "{ctx}: 收拾那一輪沒有正常進行 {last:?}"
    );
    assert_eq!(last.real_actions(), 0, "{ctx}: 還沒收斂");
    assert_eq!(s.state.open_intent_count(), 0, "{ctx}: 傳輸意圖沒收乾淨");
    for root in [&f.a, &f.b] {
        assert!(
            staging_names(root).is_empty(),
            "{ctx}: 暫存檔殘留 {:?}",
            staging_names(root)
        );
    }
    let after = all_contents(f);
    let lost: Vec<String> = before
        .difference(&after)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect();
    assert!(lost.is_empty(), "{ctx}: 內容遺失 {lost:?}");
    assert_eq!(live(&f.a), want.a, "{ctx}: A 的結果和沒崩潰時不同");
    assert_eq!(live(&f.b), want.b, "{ctx}: B 的結果和沒崩潰時不同");
}

/// 跑到第 `n` 個步驟崩潰（`n` 超過總步數就是不崩潰）。回傳這一次有沒有真的崩潰。
fn run_until_crash(f: &Fixture, faults: &Rc<Faults>, n: u32) -> bool {
    faults.arm_crash_in(n);
    let mut s = session(f, faults);
    let crashed = match s.run(true, 6) {
        Err(Halt::Crash) => true,
        Ok(_) => false,
        Err(h) => panic!("n={n}: {h:?}"),
    };
    drop(s); // 程序死了：記憶體裡的一切都沒了，只剩磁碟。
    faults.restart();
    crashed
}

#[test]
fn a_crash_at_every_step_loses_nothing_and_recovers_to_the_same_result() {
    let want = reference();
    assert!(want.steps >= 30, "情境太小，步驟數只有 {}", want.steps);
    let mut crashes = 0;
    for n in 0..=want.steps as u32 + 2 {
        let f = Fixture::new();
        baseline(&f);
        edits(&f);
        let before = all_contents(&f);
        let faults = Faults::new(7);
        if run_until_crash(&f, &faults, n) {
            crashes += 1;
        }
        let mut s = session(&f, &faults);
        let reps = s
            .run(true, 6)
            .unwrap_or_else(|h| panic!("n={n}: 重開後還是停了 {h:?}"));
        verify(&f, &s, &reps, &before, &want, &format!("在第 {n} 步崩潰"));
    }
    assert_eq!(crashes as u64, want.steps, "每一個步驟都要崩潰過一次");
}

#[test]
fn a_second_crash_in_the_middle_of_recovery_is_survivable_too() {
    let want = reference();
    let mut cases = 0u64;
    for n in 0..want.steps as u32 {
        // 量一下：第 n 步崩潰之後，收拾要幾步。
        let rec_steps = {
            let f = Fixture::new();
            baseline(&f);
            edits(&f);
            let faults = Faults::new(7);
            assert!(run_until_crash(&f, &faults, n));
            let before = faults.steps.get();
            let mut s = session(&f, &faults);
            s.run(true, 6).unwrap();
            (faults.steps.get() - before) as u32
        };
        // 收拾途中的前 16 步各崩一次，其後每 3 步一次。
        let ms: Vec<u32> = (0..rec_steps).filter(|m| *m < 16 || m % 3 == 0).collect();
        for m in ms {
            let f = Fixture::new();
            baseline(&f);
            edits(&f);
            let before = all_contents(&f);
            let faults = Faults::new(7);
            assert!(run_until_crash(&f, &faults, n));
            // 收拾途中第 m 步又崩潰。
            run_until_crash(&f, &faults, m);
            // 這次不再崩潰。
            let mut s = session(&f, &faults);
            let reps = s
                .run(true, 6)
                .unwrap_or_else(|h| panic!("n={n} m={m}: {h:?}"));
            verify(
                &f,
                &s,
                &reps,
                &before,
                &want,
                &format!("第 {n} 步崩潰、收拾途中第 {m} 步又崩潰"),
            );
            cases += 1;
        }
    }
    assert!(cases > 100, "{cases}");
}

#[test]
fn a_crash_that_keeps_repeating_at_the_same_spot_never_loses_anything() {
    // 每次重開都在收拾的同一步崩潰：永遠收拾不完也不能傷到資料（只是同步不完）。
    let want = reference();
    let _ = want.steps;
    let f = Fixture::new();
    baseline(&f);
    edits(&f);
    let before = all_contents(&f);
    let faults = Faults::new(9);
    for _ in 0..12 {
        run_until_crash(&f, &faults, 3);
        let after = all_contents(&f);
        let lost: Vec<_> = before.difference(&after).collect();
        assert!(lost.is_empty(), "{lost:?}");
    }
    // 最後正常跑完，仍然收斂到同樣的結果。
    let mut s = session(&f, &faults);
    let reps = s.run(true, 6).unwrap();
    verify(&f, &s, &reps, &before, &want, "崩潰重複 12 次之後");
}
