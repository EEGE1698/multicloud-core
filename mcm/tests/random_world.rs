//! 隨機世界：兩個真資料夾，使用者隨機新增、修改、刪除（有時剛好在同步進行到一半），
//! 加上暫時性 I/O 失敗、傳輸途中損毀、隨機時刻崩潰。不管怎麼發生，每一輪之後都必須：
//!
//! 1. 沒有任何內容遺失——這一輪開始時存在的每一份內容，結束時仍在某一側（正式路徑或回收區），
//!    除非是使用者自己在這一輪中途覆蓋或刪掉的；
//! 2. 正式路徑上出現的每一份內容，都是使用者寫過的完整內容（不會有寫到一半或損毀的版本）。
//!
//! 最後關掉所有故障、讓它收斂：兩邊一致（待處理的衝突除外）、沒有暫存檔與未結案的意圖、再跑一輪什麼都不做。
//!
//! 種子固定就能重現。預設跑 120 個種子；`MCM_RANDOM_SEEDS=2000 cargo test -p mcm --test random_world` 跑更多。

mod common;

use common::faulty::{Edit, Faults, FaultyBackend, Rng};
use common::{files, live, Fixture, ManualClock};
use mcm::engine::{local_guard, Halt, Session};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, UNIX_EPOCH};

const PATHS: [&str; 8] = [
    "a.txt",
    "b.txt",
    "d/c.txt",
    "d/e/f.txt",
    "g.txt",
    "h.dat",
    "i/j.txt",
    "k.txt",
];
const ROUNDS: usize = 12;

struct World {
    f: Fixture,
    faults: Rc<Faults>,
    destroyed: Rc<RefCell<Vec<Vec<u8>>>>,
    fired: Rc<RefCell<Vec<Edit>>>,
    rng: Rng,
    serial: u64,
    ever: BTreeSet<Vec<u8>>,
    seed: u64,
}

fn show(c: &[u8]) -> String {
    String::from_utf8_lossy(c).into_owned()
}

fn all_contents(f: &Fixture) -> BTreeSet<Vec<u8>> {
    let mut s = BTreeSet::new();
    for root in [&f.a, &f.b] {
        s.extend(files(root, true).into_values());
    }
    s
}

fn staging_names(root: &Path) -> Vec<String> {
    fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".mc-staging-"))
        .collect()
}

impl World {
    fn new(seed: u64) -> World {
        World {
            f: Fixture::new(),
            faults: Faults::new(seed),
            destroyed: Rc::new(RefCell::new(Vec::new())),
            fired: Rc::new(RefCell::new(Vec::new())),
            rng: Rng::new(seed ^ 0xABCD),
            serial: 0,
            ever: BTreeSet::new(),
            seed,
        }
    }

    /// 全世界獨一無二的內容。大小也跟著變，免得「大小一樣所以以為沒變」。
    fn fresh(&mut self, path: &str) -> Vec<u8> {
        self.serial += 1;
        let pad = "#".repeat(self.rng.below(30) as usize);
        let c = format!("v{}:{path}:{pad}", self.serial).into_bytes();
        self.ever.insert(c.clone());
        c
    }

    fn root(&self, side: u64) -> &Path {
        if side == 0 {
            &self.f.a
        } else {
            &self.f.b
        }
    }

    /// 使用者在兩輪之間動手（直接動檔案系統）。
    fn user_edits(&mut self) {
        for _ in 0..self.rng.range(0, 4) {
            let side = self.rng.below(2);
            let path = *self.rng.pick(&PATHS);
            let abs = self.root(side).join(path);
            match self.rng.below(20) {
                0..=8 => {
                    let c = self.fresh(path);
                    fs::create_dir_all(abs.parent().unwrap()).unwrap();
                    fs::write(&abs, c).unwrap();
                    // 修改時間一定往後走，免得連續兩次修改落在同一秒。
                    let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + self.serial * 3);
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&abs)
                        .unwrap()
                        .set_modified(t)
                        .unwrap();
                }
                9..=13 => {
                    let _ = fs::remove_file(&abs);
                }
                14..=15 => {
                    if let Ok(f) = fs::OpenOptions::new().write(true).open(&abs) {
                        let m = f.metadata().unwrap().modified().unwrap();
                        f.set_modified(m + Duration::from_secs(11)).unwrap();
                    }
                }
                16..=17 => {
                    // 兩邊各自建出一模一樣的檔案。
                    let c = self.fresh(path);
                    for side in 0..2 {
                        let abs = self.root(side).join(path);
                        fs::create_dir_all(abs.parent().unwrap()).unwrap();
                        fs::write(&abs, &c).unwrap();
                    }
                }
                _ => {}
            }
        }
    }

    /// 這一輪途中使用者要做的事。
    fn mid_round_edit(&mut self) -> Edit {
        let path = *self.rng.pick(&PATHS);
        match self.rng.below(5) {
            0..=2 => Edit::Write(path.to_string(), self.fresh(path)),
            3 => Edit::Delete(path.to_string()),
            _ => Edit::Touch(path.to_string()),
        }
    }

    fn session(&mut self, mid_round_edits: bool, round: usize) -> Session {
        let mut a = FaultyBackend::new(
            self.f.store("A", "A"),
            self.faults.clone(),
            self.destroyed.clone(),
        );
        let mut b = FaultyBackend::new(
            self.f.store("B", "B"),
            self.faults.clone(),
            self.destroyed.clone(),
        );
        a.fired = self.fired.clone();
        b.fired = self.fired.clone();
        if mid_round_edits {
            for _ in 0..self.rng.range(0, 2) {
                let after = self.rng.below(30) as u32;
                let e = self.mid_round_edit();
                a.schedule(after, e);
            }
            for _ in 0..self.rng.range(0, 2) {
                let after = self.rng.below(30) as u32;
                let e = self.mid_round_edit();
                b.schedule(after, e);
            }
        }
        self.f.session_with(
            Box::new(a),
            Box::new(b),
            local_guard(0),
            self.faults.clone(),
            ManualClock::new(1_000_000 + round as i64 * 1_000),
        )
    }

    fn check_round(&self, before: &BTreeSet<Vec<u8>>, round: usize, what: &str) {
        let seed = self.seed;
        let after = all_contents(&self.f);
        let destroyed = self.destroyed.borrow();
        for c in before {
            assert!(
                after.contains(c) || destroyed.contains(c),
                "種子 {seed} 第 {round} 輪（{what}）：內容遺失 {:?}",
                show(c)
            );
        }
        // 使用者在同步途中寫進去的內容，程式不能把它搬進回收區（只有使用者自己後來的動作可以讓它消失）。
        let live_now: BTreeSet<Vec<u8>> = [&self.f.a, &self.f.b]
            .iter()
            .flat_map(|r| live(r).into_values())
            .collect();
        for e in self.fired.borrow().iter() {
            if let Edit::Write(path, c) = e {
                assert!(
                    live_now.contains(c) || destroyed.contains(c),
                    "種子 {seed} 第 {round} 輪（{what}）：使用者同步途中寫入的 {path} 被程式搬進了回收區 {:?}",
                    show(c)
                );
            }
        }
        for (name, root) in [("A", &self.f.a), ("B", &self.f.b)] {
            for (path, c) in live(root) {
                assert!(
                    self.ever.contains(&c),
                    "種子 {seed} 第 {round} 輪（{what}）：{name}/{path} 出現沒人寫過的內容 {:?}",
                    show(&c)
                );
            }
        }
    }
}

fn run_world(seed: u64) -> (u64, u64, u64) {
    let mut w = World::new(seed);
    let mut crashes = 0;

    for round in 0..ROUNDS {
        w.user_edits();
        let before = all_contents(&w.f);
        w.destroyed.borrow_mut().clear();
        w.fired.borrow_mut().clear();

        let io = w.rng.below(60) as u32;
        let corrupt = if w.rng.chance(1, 3) {
            w.rng.below(250) as u32
        } else {
            0
        };
        w.faults.set_io_fail_permille(io);
        w.faults.set_corrupt_permille(corrupt);
        if w.rng.chance(1, 3) {
            let n = w.rng.below(40) as u32;
            w.faults.arm_crash_in(n);
        }

        let mut s = w.session(true, round);
        match s.run(true, 3) {
            Ok(_) => {}
            Err(Halt::Crash) => {
                crashes += 1;
                drop(s);
                w.check_round(&before, round, "崩潰當下");
                w.faults.restart();
                let mut s = w.session(false, round);
                match s.run(true, 3) {
                    Ok(_) | Err(Halt::Crash) => {}
                    Err(h) => panic!("種子 {seed} 第 {round} 輪：重開後 {h:?}"),
                }
            }
            Err(h) => panic!("種子 {seed} 第 {round} 輪：{h:?}"),
        }
        w.faults.restart();
        w.check_round(&before, round, "這一輪結束");
    }

    // 關掉所有故障，讓它收斂。
    w.faults.disarm();
    w.destroyed.borrow_mut().clear();
    w.fired.borrow_mut().clear();
    let before = all_contents(&w.f);
    let mut s = w.session(false, ROUNDS);
    let reps = s
        .run(true, 10)
        .unwrap_or_else(|h| panic!("種子 {seed}：收斂時 {h:?}"));
    w.check_round(&before, ROUNDS, "收斂");
    let last = reps.last().unwrap();
    assert!(
        last.aborted.is_none() && last.halted.is_empty(),
        "種子 {seed}：{last:?}"
    );
    assert_eq!(last.real_actions(), 0, "種子 {seed}：收斂不了 {last:?}");
    assert_eq!(
        s.state.open_intent_count(),
        0,
        "種子 {seed}：傳輸意圖沒收乾淨"
    );
    for root in [&w.f.a, &w.f.b] {
        assert!(
            staging_names(root).is_empty(),
            "種子 {seed}：暫存檔殘留 {:?}",
            staging_names(root)
        );
    }
    let (a, b): (BTreeMap<_, _>, BTreeMap<_, _>) = (live(&w.f.a), live(&w.f.b));
    let paths: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for p in paths {
        if last.problems.contains_key(p.as_str()) {
            continue;
        }
        assert_eq!(
            a.get(p).map(|c| show(c)),
            b.get(p).map(|c| show(c)),
            "種子 {seed}：{p} 兩邊不一致，而且沒有被列為待處理"
        );
    }
    (
        crashes,
        w.faults.injected_io.get(),
        w.faults.injected_corrupt.get(),
    )
}

#[test]
fn random_worlds_never_lose_or_corrupt_anything_and_always_converge() {
    let seeds: u64 = std::env::var("MCM_RANDOM_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);
    let (mut crashes, mut io, mut corrupt) = (0, 0, 0);
    for seed in 1..=seeds {
        let (c, i, k) = run_world(seed);
        crashes += c;
        io += i;
        corrupt += k;
    }
    eprintln!("種子 {seeds} 個：崩潰 {crashes} 次、暫時性失敗 {io} 次、傳輸損毀 {corrupt} 次");
    assert!(crashes > 0 && io > 0 && corrupt > 0, "故障沒有真的發生");
}
