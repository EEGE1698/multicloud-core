//! 產品版執行器：把 `sync-core` 規劃好的一輪動作，真的做到兩個後端上。
//!
//! 這是 `sync-core` 測試裡「參考版執行器」的產品版，遵守同一份協定：
//! 1. **動手前先複查前提**（規劃當下看到的現況），不一樣就跳過、留待下一輪——規劃到動手之間使用者隨時可能又改了檔案。
//! 2. **傳輸**：登記傳輸意圖 → 來源串流寫進暫存檔 → 在暫存檔上驗證 → 舊版進回收 → 暫存檔放到正式路徑 → 結案。
//!    正式路徑上永遠不會出現沒驗證過或寫到一半的內容。中途崩潰或失敗，意圖留著；下一輪開頭先收拾
//!    （能接著放上去就放，否則丟掉自己的暫存檔）；收拾完之前，這個路徑不動。
//! 3. **基準記的是傳輸當下驗證過的指紋**，不是事後再看一次（事後那一刻檔案可能又被改了，
//!    記下去就會把一次真實的修改永遠當成「沒變」）。
//! 4. 順序：**動作 → 基準**。崩潰在中間，基準還是舊的，下一輪會重新推出同樣的動作。
//!
//! 串流傳輸另外多做兩道驗證（參考版是整個讀進記憶體，沒有這個問題）：
//! - 讀進來的位元組要和規劃時的指紋一致（否則來源在規劃之後、傳輸之前變了，或快取過時）。
//! - 讀完之後來源的現況要還是規劃時那一份（傳輸途中被改動）。
//!
//! 「探針」（[`Probe`]）是給測試用的：每個會改動東西的步驟開頭呼叫一次，測試可以讓它在第 N 步「崩潰」，
//! 然後丟掉整個執行器、從磁碟上的狀態重開，驗證任何崩潰點都不丟資料。正式執行時是空的。

use crate::backend::{Backend, Clock};
use crate::hashing::HashingReader;
use crate::state::State;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::rc::Rc;
use sync_core::model::{Baseline, Fingerprint, Match};
use sync_core::store::{StagingId, StoreError, StoreResult};
use sync_core::sync::breaker::Trip;
use sync_core::sync::decision::{Action, Problem};
use sync_core::sync::guard::{Guard, GuardConfig};
use sync_core::sync::hub::{HubState, HubView};
use sync_core::sync::pair::PairKind;
use sync_core::sync::round::{Abort, Planned, RoundPlan, ScanOutcome};

/// A 側（核心稱 local）與 B 側（核心稱 remote）在狀態檔與訊息裡的名字。
pub const SIDE_A: &str = "A";
pub const SIDE_B: &str = "B";

/// 測試探針。
pub trait Probe {
    /// 每個「會改動東西」的步驟（日誌、基準…）開頭呼叫。`Err`＝這一步沒做成（崩潰或暫時性失敗）。
    fn step(&self, what: &str) -> Result<(), String>;
    /// 程序已經「死掉」了：之後的一切都不該再成功。
    fn crashed(&self) -> bool {
        false
    }
}

pub struct NoProbe;

impl Probe for NoProbe {
    fn step(&self, _what: &str) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Debug)]
pub enum Stop {
    /// 只有測試探針會製造：程序在這裡死掉了，馬上整個停下來，不做任何收尾。
    Crash,
    /// 這一項沒做成（暫時性失敗、來源變了…）：記下來，繼續下一項。
    Fail(String),
    /// 狀態檔寫不進去：整輪停下來。不知道基準和意圖有沒有落地，就不能再動任何檔案。
    Fatal(String),
}

/// 整輪停下來的原因。
#[derive(Debug, PartialEq, Eq)]
pub enum Halt {
    Crash,
    Fatal(String),
}

impl From<Stop> for Halt {
    fn from(s: Stop) -> Halt {
        match s {
            Stop::Crash => Halt::Crash,
            Stop::Fatal(m) | Stop::Fail(m) => Halt::Fatal(m),
        }
    }
}

fn store_text(e: &StoreError) -> String {
    match e {
        StoreError::Io(m) => m.clone(),
        StoreError::ChangedSinceVerified => "動手前檔案被改動了（留待下一輪重新判斷）".into(),
        StoreError::AlreadyExists => "正式路徑上已經有檔案（不覆蓋）".into(),
        StoreError::ContractViolation(m) => format!("違反後端契約：{m}"),
        StoreError::Ambiguous => "同名多份或不是一般檔案，看不出是哪一份".into(),
    }
}

fn stop_of(probe: &dyn Probe, e: &StoreError) -> Stop {
    if probe.crashed() {
        Stop::Crash
    } else {
        Stop::Fail(store_text(e))
    }
}

fn ck<T>(probe: &dyn Probe, r: StoreResult<T>) -> Result<T, Stop> {
    r.map_err(|e| stop_of(probe, &e))
}

/// 暫時性失敗當作「略過這一項」，崩潰則一路往上丟。
fn soft<T>(probe: &dyn Probe, rep: &mut RoundReport, r: StoreResult<T>) -> Result<Option<T>, Stop> {
    match ck(probe, r) {
        Ok(v) => Ok(Some(v)),
        Err(Stop::Crash) => Err(Stop::Crash),
        Err(Stop::Fail(m)) => {
            rep.notes.push(format!("略過（暫時性失敗）：{m}"));
            Ok(None)
        }
        Err(s) => Err(s),
    }
}

fn step(probe: &dyn Probe, what: &str) -> Result<(), Stop> {
    probe.step(what).map_err(|e| {
        if probe.crashed() {
            Stop::Crash
        } else {
            Stop::Fail(e)
        }
    })
}

fn fatal<E: Debug + std::fmt::Display>(e: E) -> Stop {
    Stop::Fatal(e.to_string())
}

struct NoHub;

impl HubView for NoHub {
    fn state(&self, _path: &str) -> Option<HubState> {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemOutcome {
    /// 預覽：規劃了，沒有執行。
    Planned,
    Done,
    /// 前提和規劃時不同，跳過，留待下一輪。
    SkippedStale,
    /// 這個路徑有沒結案的傳輸意圖，先不動。
    Blocked,
    Failed(String),
    /// 待處理問題：已回報，沒有動任何東西。
    Reported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemReport {
    pub path: String,
    pub action: Action,
    pub outcome: ItemOutcome,
}

#[derive(Debug, Default, Clone)]
pub struct RoundReport {
    pub applied: bool,
    pub aborted: Option<Abort>,
    pub halted: Vec<Trip>,
    pub items: Vec<ItemReport>,
    pub problems: BTreeMap<String, Problem>,
    /// 還在等二次確認的路徑。
    pub held_back: Vec<String>,
    /// 這一輪開頭收拾掉的上次殘留。
    pub recovered: Vec<String>,
    /// 預覽時：有幾筆沒結案的傳輸（`--apply` 會先收拾）。
    pub pending_intents: usize,
    /// 掃描時沒能納入同步的東西。
    pub warnings: Vec<String>,
    /// 暫存檔殘留（沒有意圖對得上的，請使用者確認）。
    pub leftovers: Vec<String>,
    /// 其他值得說的事（暫時性失敗…）。
    pub notes: Vec<String>,
}

impl RoundReport {
    /// 真的動到檔案或基準的項目數（問題回報不算）。
    pub fn real_actions(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.outcome == ItemOutcome::Done && !matches!(i.action, Action::Problem(_)))
            .count()
    }

    pub fn failures(&self) -> usize {
        self.items
            .iter()
            .filter(|i| matches!(i.outcome, ItemOutcome::Failed(_)))
            .count()
    }
}

/// 兩邊都是本機資料夾時的守門員設定：本機磁碟的列表是準的，不需要「消失要連看兩次」
/// （那是為會延遲、會回殘缺列表的雲端準備的），大量變動保險絲照開。
/// `local_root_len`＝A 側根目錄（含磁碟機代號）的長度，UTF-16 單位，用來檢查要下載到 A 的路徑會不會太長。
pub fn local_guard(local_root_len: usize) -> GuardConfig {
    GuardConfig {
        confirm: sync_core::sync::confirm::ConfirmPolicy::IMMEDIATE,
        ..GuardConfig::standard(local_root_len)
    }
}

pub struct Session {
    pub a: Box<dyn Backend>,
    pub b: Box<dyn Backend>,
    pub state: State,
    pub guard: Guard,
    pub probe: Rc<dyn Probe>,
    pub clock: Rc<dyn Clock>,
}

impl Session {
    pub fn new(
        a: Box<dyn Backend>,
        b: Box<dyn Backend>,
        state: State,
        guard: GuardConfig,
        probe: Rc<dyn Probe>,
        clock: Rc<dyn Clock>,
    ) -> Session {
        Session {
            a,
            b,
            state,
            guard: Guard::new(guard),
            probe,
            clock,
        }
    }

    /// 跑一輪。`apply=false` 只掃描與規劃，不動任何檔案、不動狀態檔（預覽）。
    pub fn round(&mut self, apply: bool) -> Result<RoundReport, Halt> {
        let mut rep = RoundReport {
            applied: apply,
            ..RoundReport::default()
        };
        self.round_inner(apply, &mut rep).map_err(Halt::from)?;
        Ok(rep)
    }

    /// 一直跑到某一輪沒有任何真動作為止（最多 `max_rounds` 輪）。回傳每一輪的報告。
    pub fn run(&mut self, apply: bool, max_rounds: usize) -> Result<Vec<RoundReport>, Halt> {
        let mut out = Vec::new();
        for _ in 0..max_rounds.max(1) {
            let rep = self.round(apply)?;
            let quiet = rep.real_actions() == 0
                || rep.aborted.is_some()
                || !rep.halted.is_empty()
                || !apply;
            out.push(rep);
            if quiet {
                break;
            }
        }
        Ok(out)
    }

    fn round_inner(&mut self, apply: bool, rep: &mut RoundReport) -> Result<(), Stop> {
        let probe = self.probe.clone();
        let probe: &dyn Probe = &*probe;

        rep.pending_intents = self.state.open_intent_count();
        if apply {
            self.settle_intents(probe, rep)?;
        }

        let l = scan(&mut *self.a);
        let r = scan(&mut *self.b);
        if probe.crashed() {
            return Err(Stop::Crash);
        }
        rep.warnings.extend(
            self.a
                .scan_warnings()
                .into_iter()
                .map(|w| format!("[{SIDE_A}] {w}")),
        );
        rep.warnings.extend(
            self.b
                .scan_warnings()
                .into_iter()
                .map(|w| format!("[{SIDE_B}] {w}")),
        );
        let open: Vec<String> = self
            .state
            .open_intents()
            .iter()
            .map(|(id, _)| id.to_string())
            .collect();
        for (side, backend) in [(SIDE_A, &*self.a), (SIDE_B, &*self.b)] {
            rep.leftovers.extend(
                backend
                    .staging_leftovers()
                    .into_iter()
                    .filter(|n| !open.contains(n))
                    .map(|n| format!("[{side}] {n}")),
            );
        }

        let now = self.clock.now();
        let plan = self
            .guard
            .plan(PairKind::Plain, &NoHub, self.state.baselines(), &l, &r, now);
        rep.held_back = self.guard.held_back().to_vec();
        let items = match plan {
            RoundPlan::Aborted(a) => {
                rep.aborted = Some(a);
                return Ok(());
            }
            RoundPlan::Halted(t) => {
                rep.halted = t;
                return Ok(());
            }
            RoundPlan::Planned(v) => v,
        };

        for it in &items {
            if !apply {
                rep.items.push(ItemReport {
                    path: it.path.clone(),
                    action: it.decision.action.clone(),
                    outcome: if matches!(it.decision.action, Action::Problem(_)) {
                        ItemOutcome::Reported
                    } else {
                        ItemOutcome::Planned
                    },
                });
                if let Action::Problem(p) = &it.decision.action {
                    rep.problems.insert(it.path.clone(), *p);
                }
                continue;
            }
            let res = self.exec(probe, it, rep);
            let outcome = match res {
                Ok(o) => o,
                Err(Stop::Crash) => return Err(Stop::Crash),
                Err(Stop::Fatal(m)) => return Err(Stop::Fatal(m)),
                Err(Stop::Fail(m)) => ItemOutcome::Failed(m),
            };
            rep.items.push(ItemReport {
                path: it.path.clone(),
                action: it.decision.action.clone(),
                outcome,
            });
        }
        Ok(())
    }

    /// 每輪開頭：收拾沒結案的傳輸意圖。
    ///
    /// - 暫存檔已經不在 → 結案（已放上去，或根本沒寫成）。
    /// - 暫存檔還在、正式路徑是空的、暫存檔驗證過是對的 → 接著放上去（往前做完）。
    /// - 其餘（正式路徑上已有檔案，可能是舊版或使用者新建的；或暫存檔不對）→ 丟掉自己的暫存檔，
    ///   正式路徑上的東西一個位元組都不碰。
    ///
    /// 讀不到、寫不了的留著，下一輪再試。
    fn settle_intents(&mut self, probe: &dyn Probe, rep: &mut RoundReport) -> Result<(), Stop> {
        for (id, intent) in self.state.open_intents() {
            let store: &mut dyn Backend = match intent.store.as_str() {
                SIDE_A => &mut *self.a,
                SIDE_B => &mut *self.b,
                _ => continue,
            };
            let staged = match soft(probe, rep, store.stat_staged(&id))? {
                Some(x) => x,
                None => continue,
            };
            if let Some(sfp) = staged {
                let cur = match soft(probe, rep, store.stat(&intent.path))? {
                    Some(x) => x,
                    None => continue,
                };
                let roll_forward = cur.is_none() && sfp.compare(&intent.expected) == Match::Same;
                let done = if roll_forward {
                    soft(probe, rep, store.commit(&id, &intent.path))?
                } else {
                    soft(probe, rep, store.discard_staged(&id))?
                };
                if done.is_none() {
                    continue;
                }
                if roll_forward {
                    if intent.store == SIDE_B {
                        self.guard.wrote(&intent.path, self.clock.now());
                    }
                    rep.recovered
                        .push(format!("接著放上去：{}（上次中斷）", intent.path));
                } else {
                    rep.recovered
                        .push(format!("丟掉上次中斷留下的暫存檔：{}", intent.path));
                }
            }
            match step(probe, "intent close") {
                Ok(()) => self.state.close_intent(id).map_err(fatal)?,
                Err(Stop::Crash) => return Err(Stop::Crash),
                Err(_) => continue,
            }
        }
        Ok(())
    }

    fn exec(
        &mut self,
        probe: &dyn Probe,
        p: &Planned,
        rep: &mut RoundReport,
    ) -> Result<ItemOutcome, Stop> {
        let path = p.path.as_str();

        // 0. 沒結案的傳輸意圖：先不動。
        if self.state.intent_blocks(path) {
            return Ok(ItemOutcome::Blocked);
        }

        // 0.5 名字擠在一起（同名多份、只差大小寫…）只是回報，不動任何東西。
        // 它是掃描當下的事實，不靠 stat 複查——而且同名多份的路徑 stat 本來就回 `Ambiguous`。
        if let Action::Problem(pr @ Problem::NameCollision) = &p.decision.action {
            rep.problems.insert(path.to_string(), *pr);
            return Ok(ItemOutcome::Reported);
        }

        // 1. 前提複查（compare-and-swap）。
        let cur_a = ck(probe, self.a.stat(path))?;
        let cur_b = ck(probe, self.b.stat(path))?;
        if cur_a != p.seen_local || cur_b != p.seen_remote {
            return Ok(ItemOutcome::SkippedStale);
        }

        // 2. 動作本體。
        let a = &p.decision.action;
        let mut verified: Option<(Fingerprint, Fingerprint)> = None;
        match a {
            Action::None
            | Action::UpdateBaselineOnly
            | Action::PairSetBaseline
            | Action::DropBaseline => {}
            Action::Problem(pr) => {
                rep.problems.insert(path.to_string(), *pr);
                return Ok(ItemOutcome::Reported);
            }
            Action::UploadLocalKeepRemoteOld
            | Action::ReuploadLocalOverDelete
            | Action::UploadNew => {
                verified = Some(self.transfer(probe, path, true, p.seen_remote.as_ref())?);
            }
            Action::DownloadRemoteRecycleLocalOld
            | Action::RedownloadRemoteOverDelete
            | Action::DownloadNew => {
                verified = Some(self.transfer(probe, path, false, p.seen_local.as_ref())?);
            }
            Action::RecycleLocal => ck(probe, self.a.recycle(path, p.seen_local.as_ref()))?,
            Action::RecycleRemote => ck(probe, self.b.recycle(path, p.seen_remote.as_ref()))?,
        }

        // 3. 基準（用驗證過的指紋）。
        match a {
            Action::UploadLocalKeepRemoteOld
            | Action::ReuploadLocalOverDelete
            | Action::UploadNew
            | Action::DownloadRemoteRecycleLocalOld
            | Action::RedownloadRemoteOverDelete
            | Action::DownloadNew => {
                step(probe, "baseline write")?;
                let (local, remote) = verified.expect("傳輸動作一定有驗證結果");
                self.state
                    .set_baseline(path, Baseline { local, remote })
                    .map_err(fatal)?;
            }
            Action::UpdateBaselineOnly | Action::PairSetBaseline => {
                step(probe, "baseline write")?;
                match (&p.seen_local, &p.seen_remote) {
                    (Some(l), Some(r)) => self
                        .state
                        .set_baseline(
                            path,
                            Baseline {
                                local: l.clone(),
                                remote: r.clone(),
                            },
                        )
                        .map_err(fatal)?,
                    _ => return Err(Stop::Fail(format!("{path}: 記基準時有一側不在"))),
                }
            }
            Action::RecycleLocal | Action::RecycleRemote | Action::DropBaseline => {
                step(probe, "baseline clear")?;
                self.state.drop_baseline(path).map_err(fatal)?;
            }
            Action::None | Action::Problem(_) => {}
        }
        Ok(ItemOutcome::Done)
    }

    /// 傳輸：登記意圖 → 來源串流寫進暫存檔 → 驗證 → 舊版進回收 → 放到正式路徑 → 結案。
    /// `up`＝A→B。回傳（A 側指紋，B 側指紋），皆為傳輸當下驗證過的。
    fn transfer(
        &mut self,
        probe: &dyn Probe,
        path: &str,
        up: bool,
        seen_dst: Option<&Fingerprint>,
    ) -> Result<(Fingerprint, Fingerprint), Stop> {
        let dst_side = if up { SIDE_B } else { SIDE_A };
        let (src, dst): (&mut dyn Backend, &mut dyn Backend) = if up {
            (&mut *self.a, &mut *self.b)
        } else {
            (&mut *self.b, &mut *self.a)
        };

        let src_fp =
            ck(probe, src.stat(path))?.ok_or_else(|| Stop::Fail(format!("{path}: 來源不見了")))?;

        step(probe, "intent open")?;
        let id: StagingId = self
            .state
            .open_intent(dst_side, path, &src_fp)
            .map_err(fatal)?;

        let reader = ck(probe, src.open_read(path))?;
        let mut tee = HashingReader::new(reader, src.hash_kinds()).map_err(Stop::Fail)?;
        let staged_fp = ck(probe, dst.stage_stream(&id, &mut tee, src_fp.mtime))?;
        let (read_bytes, read_hashes) = tee.finish();

        // 讀進來的位元組要和規劃時的指紋一致；讀完之後來源要還是規劃時那一份。
        let read_fp = Fingerprint {
            size: read_bytes,
            mtime: src_fp.mtime,
            hashes: read_hashes,
        };
        let source_moved = read_fp.compare(&src_fp) == Match::Different
            || ck(probe, src.stat(path))?.as_ref() != Some(&src_fp);
        let mismatch = src_fp.compare(&staged_fp) == Match::Different;
        if source_moved || mismatch {
            // 壞的在暫存檔上，正式路徑沒被碰過。
            ck(probe, dst.discard_staged(&id))?;
            step(probe, "intent close")?;
            self.state.close_intent(id).map_err(fatal)?;
            return Err(Stop::Fail(if source_moved {
                format!("{path}: 傳輸途中來源被改動，這一項留待下一輪")
            } else {
                format!("{path}: 傳完驗證不符，已丟掉暫存檔")
            }));
        }

        // 舊版先留。只搬規劃時看過的那一版：傳輸這幾分鐘裡使用者若又改了它，就不動它，
        // 這一項失敗，下一輪兩邊都改了會被當成衝突回報。
        ck(probe, dst.recycle(path, seen_dst))?;
        match dst.commit(&id, path) {
            Ok(()) => {}
            Err(StoreError::AlreadyExists) => {
                // 舊版進回收之後，使用者又在那裡建了新檔：不動它，暫存檔留給收拾程序丟掉，
                // 新檔下一輪當成使用者的修改正常處理。
                return Err(Stop::Fail(format!("{path}: 正式路徑上有新檔，不覆蓋")));
            }
            Err(e) => return Err(stop_of(probe, &e)),
        }
        if up {
            self.guard.wrote(path, self.clock.now());
        }
        step(probe, "intent close")?;
        self.state.close_intent(id).map_err(fatal)?;
        Ok(if up {
            (src_fp, staged_fp)
        } else {
            (staged_fp, src_fp)
        })
    }
}

fn scan(store: &mut dyn Backend) -> ScanOutcome {
    match store.list() {
        Ok(listing) => ScanOutcome::from_listing(listing),
        Err(e) => ScanOutcome::failed(store_text(&e)),
    }
}
