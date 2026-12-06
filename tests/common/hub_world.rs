//! 樞紐世界：雲 A ↔ 本機樞紐 ↔ 雲 B（測試碼）。
//!
//! 兩組同步**共用同一份本機掃描結果、各自規劃**——這正是樞紐最容易出事的情境：
//! 先執行的那組改了樞紐這份，後執行的那組手上的計畫就過期了，靠前提複查擋下來。
//!
//! 移出由驅動方負責「何時」：保留期滿、兩組對這個路徑都沒有待辦、兩朵雲都驗證過。
//! 「能不能」由 `Hub::begin_move_out` 決定（它會再驗一次，並先寫日誌才發證明）。

use super::exec::*;
use super::fake_store::{Edit, FakeStore};
use super::faults::Faults;
use super::plain_world::{CONTENTS, PATHS};
use super::rng::Rng;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use sync_core::model::{Baseline, Fingerprint, HashKind, Match};
use sync_core::store::Store;
use sync_core::sync::decision::Problem;
use sync_core::sync::guard::{Guard, GuardConfig};
use sync_core::sync::hub::{
    verify_clouds, Hub, HubState, HubView, MoveProof, MoveRefused, RecoveryObs, RecoveryPlan, Side,
};
use sync_core::sync::pair::PairKind;
use sync_core::sync::retention::Retention;
use sync_core::sync::round::RoundPlan;

#[derive(Clone, Debug)]
pub struct HubConfig {
    pub a_kinds: Vec<HashKind>,
    pub b_kinds: Vec<HashKind>,
    pub retention: Retention,
}

impl HubConfig {
    /// 兩朵雲各給一種不同的雜湊（本機得兩種都算）。
    pub fn two_kinds(retention: Retention) -> Self {
        HubConfig {
            a_kinds: vec![HashKind::Md5],
            b_kinds: vec![HashKind::QuickXor],
            retention,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RoundOpts {
    /// 先對「移出中」的路徑做崩潰復原，再掃描規劃。
    pub recover_first: bool,
    /// 先執行 B 組的計畫（A 組的計畫就會是過期的那個）。
    pub b_first: bool,
    /// 本輪結尾做移出（起算保留期＋到期的就移出）。
    pub move_out: bool,
}

impl RoundOpts {
    pub const SYNC_ONLY: RoundOpts = RoundOpts {
        recover_first: true,
        b_first: false,
        move_out: false,
    };
    pub const FULL: RoundOpts = RoundOpts {
        recover_first: true,
        b_first: false,
        move_out: true,
    };
}

pub struct HubWorld {
    pub local: FakeStore,
    pub cloud_a: FakeStore,
    pub cloud_b: FakeStore,
    pub base_a: BTreeMap<String, Baseline>,
    pub base_b: BTreeMap<String, Baseline>,
    pub problems_a: BTreeMap<String, Problem>,
    pub problems_b: BTreeMap<String, Problem>,
    pub hub: Hub<FlakyJournal>,
    pub intents: Intents,
    pub retention: Retention,
    pub clock: Rc<Cell<i64>>,
    pub faults: Rc<Faults>,
    pub log: Vec<String>,
    pub stats: Stats,
    /// 復原時發現「哪裡都找不到這份內容」的告警（路徑，預期內容）。
    /// 正常運作下只可能是使用者自己把兩朵雲的副本都弄掉了——見 `alert_explained`。
    pub alerts: Vec<(String, Option<Fingerprint>)>,
    /// 使用者弄掉過的所有內容（累計）。
    pub ever_destroyed: Vec<Vec<u8>>,
    local_kinds: Vec<HashKind>,
    /// 兩朵雲都給得出雜湊。
    pub hash_capable: bool,
    pub skip_precheck: bool,
    /// 兩組同步各一個守門員（預設全關，行為等同底層 `plan_round`）。
    pub guard_a: Guard,
    pub guard_b: Guard,
}

impl HubWorld {
    pub fn new(cfg: &HubConfig, seed: u64) -> Self {
        let clock = Rc::new(Cell::new(1_000));
        let faults = Faults::new(seed);
        let mut local_kinds = vec![HashKind::Sampled];
        for k in cfg.a_kinds.iter().chain(cfg.b_kinds.iter()) {
            if !local_kinds.contains(k) {
                local_kinds.push(*k);
            }
        }
        HubWorld {
            local: FakeStore::new("樞紐", &local_kinds, true, clock.clone(), faults.clone()),
            cloud_a: FakeStore::new("雲A", &cfg.a_kinds, true, clock.clone(), faults.clone()),
            cloud_b: FakeStore::new("雲B", &cfg.b_kinds, true, clock.clone(), faults.clone()),
            base_a: BTreeMap::new(),
            base_b: BTreeMap::new(),
            problems_a: BTreeMap::new(),
            problems_b: BTreeMap::new(),
            hub: Hub::new(FlakyJournal::new(faults.clone())),
            intents: Intents::default(),
            retention: cfg.retention,
            clock,
            faults,
            log: Vec::new(),
            stats: Stats::default(),
            alerts: Vec::new(),
            ever_destroyed: Vec::new(),
            local_kinds,
            hash_capable: !cfg.a_kinds.is_empty() && !cfg.b_kinds.is_empty(),
            skip_precheck: false,
            guard_a: Guard::new(GuardConfig::OFF),
            guard_b: Guard::new(GuardConfig::OFF),
        }
    }

    /// 兩組同步都換上同一份守門員設定。
    pub fn with_guard(mut self, cfg: GuardConfig) -> Self {
        self.guard_a = Guard::new(cfg);
        self.guard_b = Guard::new(cfg);
        self
    }

    pub fn now(&self) -> i64 {
        self.clock.get()
    }

    pub fn advance(&self, secs: i64) {
        self.clock.set(self.clock.get() + secs);
    }

    pub fn retention_secs(&self) -> i64 {
        self.retention.secs()
    }

    // ------------------------------------------------------------------
    // 一輪
    // ------------------------------------------------------------------

    pub fn round(&mut self, o: RoundOpts) -> Result<(), Stop> {
        self.stats.rounds += 1;
        self.problems_a.clear();
        self.problems_b.clear();
        if o.recover_first {
            self.recover_all()?;
            settle_intents(
                &self.faults,
                &mut self.log,
                &mut self.intents,
                &mut [&mut self.local, &mut self.cloud_a, &mut self.cloud_b],
            )?;
        }
        let l = scan(&self.faults, &mut self.local);
        let ra = scan(&self.faults, &mut self.cloud_a);
        let rb = scan(&self.faults, &mut self.cloud_b);
        if self.faults.crashed() {
            return Err(Stop::Crash);
        }
        // 程式自己在雲端寫過的路徑，先記進各自的帳本再規劃。
        for (path, at) in self.cloud_a.take_commits() {
            self.guard_a.wrote(&path, at);
        }
        for (path, at) in self.cloud_b.take_commits() {
            self.guard_b.wrote(&path, at);
        }
        let now = self.clock.get();
        let pa = self
            .guard_a
            .plan(PairKind::Hub, &self.hub, &self.base_a, &l, &ra, now);
        let pb = self
            .guard_b
            .plan(PairKind::Hub, &self.hub, &self.base_b, &l, &rb, now);
        self.stats.held_back +=
            (self.guard_a.held_back().len() + self.guard_b.held_back().len()) as u64;

        // 這一輪「兩組對它都沒有待辦」的路徑才可能移出；任何一組掃描失敗就整輪不移出。
        let mut pending: BTreeSet<String> = self.intents.paths().into_iter().collect();
        let mut complete = true;
        for p in [&pa, &pb] {
            match p {
                RoundPlan::Planned(v) => pending.extend(v.iter().map(|x| x.path.clone())),
                RoundPlan::Aborted(_) | RoundPlan::Halted(_) => complete = false,
            }
        }

        let order = if o.b_first {
            [(Side::B, pb), (Side::A, pa)]
        } else {
            [(Side::A, pa), (Side::B, pb)]
        };
        for (side, plan) in order {
            self.run_plan(side, plan)?;
        }
        if o.move_out && complete {
            self.move_out_pass(&pending)?;
        }
        Ok(())
    }

    fn run_plan(&mut self, side: Side, plan: RoundPlan) -> Result<(), Stop> {
        let items = match plan {
            RoundPlan::Aborted(a) => {
                self.stats.aborted += 1;
                self.log.push(format!("本輪中止({side:?}): {a:?}"));
                return Ok(());
            }
            RoundPlan::Halted(t) => {
                self.stats.halted += 1;
                self.log
                    .push(format!("保險絲跳了({side:?})，本輪不動: {t:?}"));
                return Ok(());
            }
            RoundPlan::Planned(v) => v,
        };
        for it in &items {
            let r = {
                let (remote, base, problems, tag) = match side {
                    Side::A => (
                        &mut self.cloud_a,
                        &mut self.base_a,
                        &mut self.problems_a,
                        "A",
                    ),
                    Side::B => (
                        &mut self.cloud_b,
                        &mut self.base_b,
                        &mut self.problems_b,
                        "B",
                    ),
                };
                let mut ctx = Ctx {
                    tag,
                    local: &mut self.local,
                    remote,
                    base,
                    hub: Some(&mut self.hub),
                    faults: &self.faults,
                    log: &mut self.log,
                    problems,
                    intents: &mut self.intents,
                    skip_precheck: self.skip_precheck,
                };
                exec(&mut ctx, it)
            };
            tally(&mut self.stats, &mut self.log, it, r)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 移出
    // ------------------------------------------------------------------

    /// 稽核（不是被測的程式碼）：放行的此刻，兩朵雲必須都握有與本機位元組相同的檔。
    fn release_checked(&mut self, proof: MoveProof) -> Result<(), Stop> {
        let p = proof.path();
        if let Some(lb) = self.local.get(p).cloned() {
            let a_ok = self.cloud_a.get(p) == Some(&lb);
            let b_ok = self.cloud_b.get(p) == Some(&lb);
            if !(a_ok && b_ok) {
                self.faults.violate(format!(
                    "放行 {p} 的此刻兩朵雲沒有都握有相同內容（A:{a_ok} B:{b_ok}）"
                ));
            }
        }
        ck(&self.faults, self.local.release_verified(proof))
    }

    fn move_out_pass(&mut self, pending: &BTreeSet<String>) -> Result<(), Stop> {
        let f = self.faults.clone();
        let now = self.clock.get();
        for p in self.local.paths() {
            if pending.contains(&p) || self.hub.state(&p) != Some(HubState::OnLocal) {
                continue;
            }
            // 掃描之後使用者可能動過，所以用這一刻的現況。
            let l = match soft(&f, &mut self.log, self.local.stat(&p))? {
                Some(Some(x)) => x,
                _ => continue,
            };
            let a = match soft(&f, &mut self.log, self.cloud_a.stat(&p))? {
                Some(x) => x,
                None => continue,
            };
            let b = match soft(&f, &mut self.log, self.cloud_b.stat(&p))? {
                Some(x) => x,
                None => continue,
            };
            if verify_clouds(&l, a.as_ref(), b.as_ref()).is_ok()
                && soft(&f, &mut self.log, self.hub.mark_verified(&p, now, &l))?.is_none()
            {
                continue;
            }
            if !self.hub.due_for_move_out(&p, now, self.retention, &l) {
                continue;
            }
            match self
                .hub
                .begin_move_out(&p, Some(&l), a.as_ref(), b.as_ref())
            {
                Ok(proof) => {
                    match self.release_checked(proof) {
                        Ok(()) => {}
                        Err(Stop::Crash) => return Err(Stop::Crash),
                        Err(Stop::Fail(m)) => {
                            self.stats.soft_failures += 1;
                            self.log.push(format!("{p}: 釋放沒成功（留待復原）: {m}"));
                            continue;
                        }
                    }
                    if soft(&f, &mut self.log, self.hub.complete_move_out(&p))?.is_some() {
                        self.stats.moved_out += 1;
                    }
                }
                Err(MoveRefused::Journal(e)) => {
                    if f.crashed() {
                        return Err(Stop::Crash);
                    }
                    self.stats.soft_failures += 1;
                    self.log.push(format!("{p}: 日誌寫不進去，不移出: {e:?}"));
                }
                Err(other) => self.log.push(format!("{p}: 暫不移出: {other:?}")),
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 崩潰復原
    // ------------------------------------------------------------------

    pub fn recover_all(&mut self) -> Result<(), Stop> {
        let f = self.faults.clone();
        for p in self.hub.moving_out_paths() {
            let l = match soft(&f, &mut self.log, self.local.stat(&p))? {
                Some(x) => x,
                None => continue,
            };
            let a = match soft(&f, &mut self.log, self.cloud_a.stat(&p))? {
                Some(x) => x,
                None => continue,
            };
            let b = match soft(&f, &mut self.log, self.cloud_b.stat(&p))? {
                Some(x) => x,
                None => continue,
            };
            let expect = self.hub.entry(&p).and_then(|e| e.expect);
            let recycled = expect.as_ref().is_some_and(|e| {
                self.local.recycled_matches(&p, e)
                    || self.cloud_a.recycled_matches(&p, e)
                    || self.cloud_b.recycled_matches(&p, e)
            });
            let plan = self.hub.plan_recovery(
                &p,
                &RecoveryObs {
                    local: l.as_ref(),
                    cloud_a: a.as_ref(),
                    cloud_b: b.as_ref(),
                    recycled_copy_exists: recycled,
                },
            );
            self.stats.recoveries += 1;
            match plan {
                RecoveryPlan::NothingToDo => {}
                RecoveryPlan::ResumeMoveOut => {
                    let proof =
                        match self
                            .hub
                            .resume_move_out(&p, l.as_ref(), a.as_ref(), b.as_ref())
                        {
                            Ok(pr) => pr,
                            Err(e) => {
                                self.faults.violate(format!(
                                    "{p}: 復原計畫說可續做，resume 卻拒絕: {e:?}"
                                ));
                                continue;
                            }
                        };
                    match self.release_checked(proof) {
                        Ok(()) => {}
                        Err(Stop::Crash) => return Err(Stop::Crash),
                        Err(Stop::Fail(m)) => {
                            self.stats.soft_failures += 1;
                            self.log.push(format!("{p}: 復原釋放沒成功: {m}"));
                            continue;
                        }
                    }
                    if soft(&f, &mut self.log, self.hub.complete_move_out(&p))?.is_some() {
                        self.stats.moved_out += 1;
                    }
                }
                RecoveryPlan::Revert => {
                    soft(&f, &mut self.log, self.hub.revert_move_out(&p))?;
                }
                RecoveryPlan::MarkMovedOut { content_found, .. } => {
                    if !content_found {
                        self.log.push(format!("ALERT {p}: 哪裡都找不到這份內容"));
                        if !self.alerts.iter().any(|(q, _)| q == &p) {
                            self.alerts.push((p.clone(), expect.clone()));
                        }
                    }
                    soft(&f, &mut self.log, self.hub.complete_move_out(&p))?;
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 使用者動作與觀察
    // ------------------------------------------------------------------

    pub fn user_op(&mut self, rng: &mut Rng) {
        self.clock.set(self.clock.get() + rng.range(0, 4));
        if rng.chance(1, 8) {
            // 偶爾過很久（讓保留期有機會到）。
            self.clock.set(self.clock.get() + rng.range(0, 2 * 3600));
        }
        let path = *rng.pick(&PATHS);
        let which = rng.below(8);
        let s = match which {
            0..=2 => &mut self.local,
            3..=5 => &mut self.cloud_a,
            _ => &mut self.cloud_b,
        };
        let name = s.name.clone();
        match rng.below(10) {
            0..=5 => {
                let c = rng.pick(&CONTENTS);
                self.log.push(format!(
                    "USER {name} 寫 {path}={:?}",
                    String::from_utf8_lossy(c)
                ));
                s.user_write(path, c)
            }
            6 | 7 => {
                self.log.push(format!("USER {name} 刪 {path}"));
                s.user_delete(path);
            }
            8 => {
                self.log.push(format!("USER {name} touch {path}"));
                s.user_touch(path)
            }
            _ => {
                if let Some(b) = s.user_delete(path) {
                    let to = rng.pick(&PATHS);
                    self.log.push(format!("USER {name} 改名 {path}→{to}"));
                    s.user_write(to, &b);
                }
            }
        }
    }

    /// 使用者在三處弄掉的內容（取走並清空）。
    pub fn take_destroyed(&mut self) -> Vec<Vec<u8>> {
        let mut d = self.local.take_destroyed();
        d.extend(self.cloud_a.take_destroyed());
        d.extend(self.cloud_b.take_destroyed());
        self.ever_destroyed.extend(d.iter().cloned());
        d
    }

    /// 這個告警說的內容，是不是使用者自己弄掉過的？（是＝合理；不是＝程式讓內容憑空消失，bug。）
    pub fn alert_explained(&self, expect: &Option<Fingerprint>) -> bool {
        match expect {
            None => false,
            Some(e) => self.ever_destroyed.iter().any(|b| {
                Fingerprint::of_bytes(b, e.mtime, &self.local_kinds).compare(e) == Match::Same
            }),
        }
    }

    /// 預約一個「一輪進行到一半時」使用者在某處做的動作。
    pub fn schedule_mid_round(&mut self, rng: &mut Rng) {
        let path = rng.pick(&PATHS).to_string();
        let edit = match rng.below(6) {
            0..=3 => Edit::Write(path, rng.pick(&CONTENTS).to_vec()),
            4 => Edit::Delete(path),
            _ => Edit::Touch(path),
        };
        let after = rng.below(40) as u32;
        let which = rng.below(3);
        self.log
            .push(format!("PLAN 第{after}次操作前 在{which} 做 {edit:?}"));
        match which {
            0 => self.local.schedule(after, edit),
            1 => self.cloud_a.schedule(after, edit),
            _ => self.cloud_b.schedule(after, edit),
        }
    }

    /// 這份內容在三處的活檔案或回收區裡找得到嗎？
    pub fn holds(&self, content: &[u8]) -> bool {
        self.content_set().contains(content)
    }

    /// 活檔案＋所有回收區裡出現過的內容。
    pub fn content_set(&self) -> BTreeSet<Vec<u8>> {
        let mut s = self.local.all_contents();
        s.extend(self.cloud_a.all_contents());
        s.extend(self.cloud_b.all_contents());
        s
    }

    /// 關掉故障，一直跑到某一輪什麼都沒動為止。超過 `max` 輪還在動＝來回震盪。
    /// 有二次確認的話，每輪讓時間往前走，並要求連續安靜夠久（見 `settle_pacing`）。
    pub fn settle(&mut self, max: usize, move_out: bool) -> Result<usize, String> {
        self.faults.disarm();
        self.faults.restart();
        for st in [&mut self.local, &mut self.cloud_a, &mut self.cloud_b] {
            st.clear_schedule();
        }
        let (step, quiet_needed) = settle_pacing(self.guard_a.config());
        let mut quiet = 0;
        for i in 0..max + quiet_needed {
            let before = self.stats.clone();
            let o = RoundOpts {
                recover_first: true,
                b_first: i % 2 == 1,
                move_out,
            };
            self.round(o)
                .map_err(|e| format!("收斂階段不該失敗: {e:?}"))?;
            let after = &self.stats;
            if after.real_actions == before.real_actions
                && after.moved_out == before.moved_out
                && after.recoveries == before.recoveries
                && self.intents.open.is_empty()
            {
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

    /// 收斂後的整體檢查（只適用於兩朵雲都有雜湊的世界）。
    pub fn converged_report(&self) -> Result<(), String> {
        if !self.intents.open.is_empty() {
            return Err(format!(
                "還有沒結案的傳輸意圖: {:?}\n{}",
                self.intents.open,
                self.dump()
            ));
        }
        let mut all: BTreeSet<String> = self.local.paths().into_iter().collect();
        all.extend(self.cloud_a.paths());
        all.extend(self.cloud_b.paths());
        all.extend(self.problems_a.keys().cloned());
        all.extend(self.problems_b.keys().cloned());
        for p in all {
            let l = self.local.get(&p);
            let a = self.cloud_a.get(&p);
            let b = self.cloud_b.get(&p);
            let st = self.hub.state(&p);
            for (name, c, pr) in [
                ("A", a, self.problems_a.get(&p)),
                ("B", b, self.problems_b.get(&p)),
            ] {
                let ok = match (pr.is_some(), l, c) {
                    // 回報了衝突：兩邊確實都在、確實不同。
                    (true, Some(l), Some(c)) => l != c,
                    (true, _, _) => false,
                    // 沒回報：本機有 → 雲端也要有且相同。
                    (false, Some(l), Some(c)) => l == c,
                    (false, Some(_), None) => false,
                    // 本機沒有：已移出（雲端在）或已刪除／本來就沒有（雲端也沒有）。
                    (false, None, Some(_)) => st == Some(HubState::MovedOut),
                    (false, None, None) => st != Some(HubState::MovedOut),
                };
                if !ok {
                    return Err(format!(
                        "{p}: 雲{name} 未收斂 樞紐={l:?} 雲={c:?} 狀態={st:?} 問題={pr:?}\n{}",
                        self.dump()
                    ));
                }
            }
            if st == Some(HubState::MovedOut)
                && !self.problems_a.contains_key(&p)
                && !self.problems_b.contains_key(&p)
                && a != b
            {
                return Err(format!(
                    "{p}: 已移出，兩朵雲卻不一樣 A={a:?} B={b:?}\n{}",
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
        let states: Vec<String> = PATHS
            .iter()
            .filter_map(|p| self.hub.entry(p).map(|e| format!("{p}:{:?}", e.state)))
            .collect();
        let tail: Vec<_> = self.log.iter().rev().take(30).rev().cloned().collect();
        format!(
            "樞紐: [{}] 回收{} 放行{}\n雲A: [{}] 回收{}\n雲B: [{}] 回收{}\n樞紐狀態: {:?}\n基準A: {:?}\n基準B: {:?}\n問題A: {:?} 問題B: {:?}\n告警: {:?}\n統計: {:?}\n最近紀錄:\n  {}",
            show(&self.local),
            self.local.bin().len(),
            self.local.released.len(),
            show(&self.cloud_a),
            self.cloud_a.bin().len(),
            show(&self.cloud_b),
            self.cloud_b.bin().len(),
            states,
            self.base_a.keys().collect::<Vec<_>>(),
            self.base_b.keys().collect::<Vec<_>>(),
            self.problems_a,
            self.problems_b,
            self.alerts.iter().map(|(p, _)| p).collect::<Vec<_>>(),
            self.stats,
            tail.join("\n  ")
        )
    }
}
