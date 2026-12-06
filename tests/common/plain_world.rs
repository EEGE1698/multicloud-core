//! 一般「本機↔雲」世界：一組同步，沒有樞紐（測試碼）。

use super::exec::*;
use super::fake_store::FakeStore;
use super::faults::Faults;
use super::rng::Rng;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use sync_core::model::{Baseline, HashKind};
use sync_core::sync::decision::Problem;
use sync_core::sync::guard::{Guard, GuardConfig};
use sync_core::sync::hub::{HubState, HubView};
use sync_core::sync::pair::PairKind;
use sync_core::sync::round::RoundPlan;

pub const PATHS: [&str; 3] = ["a.txt", "dir/b.txt", "c.txt"];
/// 三個同大小（2）、兩個同大小（4）、一個 6：同大小不同內容才逼得出「只有雜湊分得出來」。
pub const CONTENTS: [&[u8]; 6] = [b"aa", b"bb", b"cc", b"dddd", b"eeee", b"ffffff"];

pub struct NoHub;
impl HubView for NoHub {
    fn state(&self, _path: &str) -> Option<HubState> {
        None
    }
}

#[derive(Clone, Debug)]
pub struct PlainConfig {
    /// 雲端給得出的雜湊種類；空＝沒有雜湊（MEGA 走 rclone 那種）。
    pub remote_kinds: Vec<HashKind>,
    pub remote_preserves_mtime: bool,
}

pub struct PlainWorld {
    pub local: FakeStore,
    pub remote: FakeStore,
    pub base: BTreeMap<String, Baseline>,
    pub problems: BTreeMap<String, Problem>,
    pub intents: Intents,
    pub clock: Rc<Cell<i64>>,
    pub faults: Rc<Faults>,
    pub log: Vec<String>,
    pub stats: Stats,
    pub hash_capable: bool,
    pub skip_precheck: bool,
    /// 守門員。預設全關（行為等同底層 `plan_round`，舊的協定測試靠這個保持原樣）。
    pub guard: Guard,
}

impl PlainWorld {
    pub fn new(cfg: &PlainConfig, seed: u64) -> Self {
        let clock = Rc::new(Cell::new(1_000));
        let faults = Faults::new(seed);
        let mut local_kinds = vec![HashKind::Sampled];
        local_kinds.extend(cfg.remote_kinds.iter().copied());
        PlainWorld {
            local: FakeStore::new("本機", &local_kinds, true, clock.clone(), faults.clone()),
            remote: FakeStore::new(
                "雲端",
                &cfg.remote_kinds,
                cfg.remote_preserves_mtime,
                clock.clone(),
                faults.clone(),
            ),
            base: BTreeMap::new(),
            problems: BTreeMap::new(),
            intents: Intents::default(),
            clock,
            faults,
            log: Vec::new(),
            stats: Stats::default(),
            hash_capable: !cfg.remote_kinds.is_empty(),
            skip_precheck: false,
            guard: Guard::new(GuardConfig::OFF),
        }
    }

    pub fn advance(&self, secs: i64) {
        self.clock.set(self.clock.get() + secs);
    }

    /// 換上守門員設定（保險絲、二次確認）。
    pub fn with_guard(mut self, cfg: GuardConfig) -> Self {
        self.guard = Guard::new(cfg);
        self
    }

    pub fn round(&mut self) -> Result<(), Stop> {
        self.stats.rounds += 1;
        self.problems.clear();
        settle_intents(
            &self.faults,
            &mut self.log,
            &mut self.intents,
            &mut [&mut self.local, &mut self.remote],
        )?;
        let l = scan(&self.faults, &mut self.local);
        let r = scan(&self.faults, &mut self.remote);
        if self.faults.crashed() {
            return Err(Stop::Crash);
        }
        // 程式自己在雲端寫過的路徑，先記進帳本再規劃。
        for (path, at) in self.remote.take_commits() {
            self.guard.wrote(&path, at);
        }
        let now = self.clock.get();
        let planned = self
            .guard
            .plan(PairKind::Plain, &NoHub, &self.base, &l, &r, now);
        self.stats.held_back += self.guard.held_back().len() as u64;
        let items = match planned {
            RoundPlan::Aborted(a) => {
                self.stats.aborted += 1;
                self.log.push(format!("本輪中止: {a:?}"));
                return Ok(());
            }
            RoundPlan::Halted(t) => {
                self.stats.halted += 1;
                self.log.push(format!("保險絲跳了，本輪不動: {t:?}"));
                return Ok(());
            }
            RoundPlan::Planned(v) => v,
        };
        for it in &items {
            let mut ctx = Ctx {
                tag: "P",
                local: &mut self.local,
                remote: &mut self.remote,
                base: &mut self.base,
                hub: None,
                faults: &self.faults,
                log: &mut self.log,
                problems: &mut self.problems,
                intents: &mut self.intents,
                skip_precheck: self.skip_precheck,
            };
            let r = exec(&mut ctx, it);
            tally(&mut self.stats, &mut self.log, it, r)?;
        }
        Ok(())
    }

    /// 關掉故障，一直跑到某一輪沒有任何真動作為止。超過 `max` 輪還在動＝來回震盪。
    /// 有二次確認的話，每輪讓時間往前走，並要求連續安靜夠久（見 `settle_pacing`）。
    pub fn settle(&mut self, max: usize) -> Result<usize, String> {
        self.faults.disarm();
        self.faults.restart();
        self.local.clear_schedule();
        self.remote.clear_schedule();
        let (step, quiet_needed) = settle_pacing(self.guard.config());
        let mut quiet = 0;
        for i in 0..max + quiet_needed {
            let before = self.stats.real_actions;
            self.round()
                .map_err(|e| format!("收斂階段不該失敗: {e:?}"))?;
            if self.stats.real_actions == before && self.intents.open.is_empty() {
                quiet += 1;
                if quiet >= quiet_needed {
                    return Ok(i + 1 - quiet);
                }
            } else {
                quiet = 0;
            }
            self.clock.set(self.clock.get() + step);
        }
        Err(format!(
            "{max} 輪後仍在動作（疑似來回震盪）\n{}",
            self.dump()
        ))
    }

    pub fn content_set(&self) -> BTreeSet<Vec<u8>> {
        let mut s = self.local.all_contents();
        s.extend(self.remote.all_contents());
        s
    }

    /// 使用者在兩側弄掉的內容（取走並清空）。
    pub fn take_destroyed(&mut self) -> Vec<Vec<u8>> {
        let mut d = self.local.take_destroyed();
        d.extend(self.remote.take_destroyed());
        d
    }

    pub fn user_op(&mut self, rng: &mut Rng) {
        self.clock.set(self.clock.get() + rng.range(0, 4));
        let path = *rng.pick(&PATHS);
        let local_side = rng.chance(1, 2);
        let s = if local_side {
            &mut self.local
        } else {
            &mut self.remote
        };
        match rng.below(10) {
            0..=5 => s.user_write(path, rng.pick(&CONTENTS)),
            6 | 7 => {
                s.user_delete(path);
            }
            8 => s.user_touch(path),
            _ => {
                // 改名：搬到別的路徑
                if let Some(b) = s.user_delete(path) {
                    s.user_write(rng.pick(&PATHS), &b);
                }
            }
        }
    }

    /// 預約一個「一輪進行到一半時」使用者在某一側做的動作。
    pub fn schedule_mid_round(&mut self, rng: &mut Rng) {
        use super::fake_store::Edit;
        let path = rng.pick(&PATHS).to_string();
        let edit = match rng.below(6) {
            0..=3 => Edit::Write(path, rng.pick(&CONTENTS).to_vec()),
            4 => Edit::Delete(path),
            _ => Edit::Touch(path),
        };
        let after = rng.below(25) as u32;
        if rng.chance(1, 2) {
            self.local.schedule(after, edit);
        } else {
            self.remote.schedule(after, edit);
        }
    }

    /// 收斂後的狀態檢查。只適用於有雜湊的世界——沒雜湊時「大小相同、時間又近」的改動
    /// 本來就偵測不到，那是已知限制，不是缺陷。
    pub fn converged_report(&self) -> Result<(), String> {
        if !self.intents.open.is_empty() {
            return Err(format!(
                "還有沒結案的傳輸意圖: {:?}\n{}",
                self.intents.open,
                self.dump()
            ));
        }
        let mut all: BTreeSet<String> = self.local.paths().into_iter().collect();
        all.extend(self.remote.paths());
        all.extend(self.problems.keys().cloned());
        for p in all {
            let (l, r) = (self.local.get(&p), self.remote.get(&p));
            if self.problems.contains_key(&p) {
                if !(l.is_some() && r.is_some() && l != r) {
                    return Err(format!(
                        "{p}: 回報了衝突，但兩邊其實沒有衝突 local={l:?} remote={r:?}\n{}",
                        self.dump()
                    ));
                }
            } else if l != r {
                return Err(format!(
                    "{p}: 沒有衝突卻兩邊不同 local={l:?} remote={r:?}\n{}",
                    self.dump()
                ));
            }
        }
        Ok(())
    }

    pub fn dump(&self) -> String {
        let show = |s: &FakeStore| {
            s.paths()
                .iter()
                .map(|p| format!("{p}={:?}", String::from_utf8_lossy(s.get(p).unwrap())))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let tail: Vec<_> = self.log.iter().rev().take(25).rev().cloned().collect();
        format!(
            "本機: [{}] 回收{}\n雲端: [{}] 回收{}\n基準: {:?}\n問題: {:?}\n意圖: {:?}\n統計: {:?}\n最近紀錄:\n  {}",
            show(&self.local),
            self.local.bin().len(),
            show(&self.remote),
            self.remote.bin().len(),
            self.base.keys().collect::<Vec<_>>(),
            self.problems,
            self.intents.open.keys().map(|k| (k.0.clone(), k.1.to_string())).collect::<Vec<_>>(),
            self.stats,
            tail.join("\n  ")
        )
    }
}
