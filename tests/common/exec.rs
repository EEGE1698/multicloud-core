//! 參考執行器（測試碼）：把規劃好的一項動作真的套用到假後端上。
//!
//! 它遵守同步引擎文件裡寫的契約，也是這份測試要驗證的對象：
//! 1. 動手前先複查前提（規劃當下看到的現況），不一樣就跳過——否則兩組同步用同一份掃描結果
//!    各自規劃時，後執行的那組會對「已經被改過的檔案」做出錯的事。
//! 2. 傳輸：登記「傳輸意圖」→ 寫到暫存檔 → 在暫存檔上驗證 → 舊版進回收 → 暫存檔放到正式路徑 → 結案。
//!    正式路徑上永遠不會出現沒驗證過或損毀的內容。中途崩潰或失敗，意圖留著，
//!    下一輪開頭先收拾（能接著放上去就放，否則丟掉自己的暫存檔）；收拾完之前這個路徑不動。
//! 3. 基準記的是**傳輸當下驗證過的指紋**，不是事後再 stat 一次（事後那一刻檔案可能又被改了，
//!    記下去就會把一次真實的修改永遠當成「沒變」）。
//! 4. 順序：動作 → 樞紐效果 → 基準。崩潰在中間，基準還是舊的，下一輪會重新推出同樣的效果。

use super::fake_store::FakeStore;
use super::faults::Faults;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::rc::Rc;
use sync_core::model::{Baseline, Fingerprint, Match};
use sync_core::store::{StagingId, Store, StoreError};
use sync_core::sync::confirm::ConfirmPolicy;
use sync_core::sync::decision::{Action, Problem};
use sync_core::sync::guard::GuardConfig;
use sync_core::sync::hub::{Hub, HubEntry, HubState, HubView, Journal, JournalError, MemJournal};
use sync_core::sync::round::{Planned, ScanOutcome};

#[derive(Debug)]
pub enum Stop {
    /// 程序在這裡死掉了：馬上整個停下來，不做任何收尾。
    Crash,
    /// 這一項沒做成（暫時性失敗、來源變了…）：記下來，繼續下一項。
    Fail(String),
}

pub fn ck<T, E: Debug>(faults: &Faults, r: Result<T, E>) -> Result<T, Stop> {
    r.map_err(|e| {
        if faults.crashed() {
            Stop::Crash
        } else {
            Stop::Fail(format!("{e:?}"))
        }
    })
}

/// 暫時性失敗當作「略過這一項」，崩潰則一路往上丟。
pub fn soft<T, E: Debug>(
    faults: &Faults,
    log: &mut Vec<String>,
    r: Result<T, E>,
) -> Result<Option<T>, Stop> {
    match ck(faults, r) {
        Ok(v) => Ok(Some(v)),
        Err(Stop::Crash) => Err(Stop::Crash),
        Err(Stop::Fail(m)) => {
            log.push(format!("略過（暫時性失敗）: {m}"));
            Ok(None)
        }
    }
}

/// 一個會改東西的步驟（日誌、基準…）的開頭：可能崩潰、可能暫時失敗。
pub fn step(faults: &Faults, what: &str) -> Result<(), Stop> {
    faults.step(what).map_err(|e| {
        if faults.crashed() {
            Stop::Crash
        } else {
            Stop::Fail(e)
        }
    })
}

/// 收斂階段的節奏：（每輪讓時間走幾秒，要連續幾輪沒動作才算收斂）。
///
/// 有二次確認時，「雲端消失」的結論要等時間：每輪往前走一個最小間隔，
/// 而且要連續安靜到足以涵蓋「寫入寬限期＋確認次數」，才能說真的沒有待辦。
/// 沒有二次確認（舊的協定測試）維持原樣：時間不動、一輪沒動作就收斂。
pub fn settle_pacing(cfg: &GuardConfig) -> (i64, usize) {
    let c = cfg.confirm;
    if c == ConfirmPolicy::IMMEDIATE {
        return (0, 1);
    }
    let step = c.min_gap_secs.max(1);
    let quiet = (c.write_grace_secs / step).max(0) as usize + c.rounds as usize + 2;
    (step, quiet)
}

pub fn scan(_faults: &Faults, store: &mut FakeStore) -> ScanOutcome {
    match store.list() {
        Ok(listing) => ScanOutcome::from_listing(listing),
        Err(e) => ScanOutcome::failed(format!("{e:?}")),
    }
}

/// 會失敗、會在任意步驟崩潰的日誌（代表 SQLite）。崩潰前寫進去的東西保留。
pub struct FlakyJournal {
    pub inner: MemJournal,
    faults: Rc<Faults>,
    /// 測試指定：接下來幾次 `put` 一定失敗（不影響其他操作）。
    pub fail_puts: Rc<Cell<u32>>,
}

impl FlakyJournal {
    pub fn new(faults: Rc<Faults>) -> Self {
        FlakyJournal {
            inner: MemJournal::new(),
            faults,
            fail_puts: Rc::new(Cell::new(0)),
        }
    }
}

impl Journal for FlakyJournal {
    fn get(&self, path: &str) -> Option<HubEntry> {
        self.inner.get(path)
    }
    fn put(&mut self, path: &str, entry: HubEntry) -> Result<(), JournalError> {
        if self.fail_puts.get() > 0 {
            self.fail_puts.set(self.fail_puts.get() - 1);
            return Err(JournalError("injected: journal put".into()));
        }
        self.faults.step("journal put").map_err(JournalError)?;
        self.inner.put(path, entry)
    }
    fn paths_in(&self, state: HubState) -> Vec<String> {
        self.inner.paths_in(state)
    }
}

/// 一筆沒結案的傳輸：要把 `expected` 這份內容放到目的後端的 `path`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub path: String,
    pub expected: Fingerprint,
}

/// 傳輸意圖日誌（正式版同樣放 SQLite）。鍵＝（目的後端名稱，暫存檔身分）。
#[derive(Default, Debug, Clone)]
pub struct Intents {
    pub open: BTreeMap<(String, StagingId), Intent>,
    next_serial: u64,
}

impl Intents {
    pub fn paths(&self) -> Vec<String> {
        self.open.values().map(|i| i.path.clone()).collect()
    }
    /// 這個路徑在這兩個後端上有沒有沒結案的傳輸。
    pub fn blocks(&self, path: &str, stores: [&str; 2]) -> bool {
        self.open
            .iter()
            .any(|((store, _), i)| i.path == path && stores.contains(&store.as_str()))
    }
}

/// 每輪開頭：收拾沒結案的傳輸意圖。
///
/// - 暫存檔已經不在 → 結案（已放上去，或根本沒寫成）。
/// - 暫存檔還在、正式路徑是空的、暫存檔驗證過是對的 → 接著放上去（往前做完）。
/// - 其餘（正式路徑上已有檔案，可能是舊版或使用者新建的；或暫存檔不對）→ 丟掉自己的暫存檔，
///   正式路徑上的東西一個位元組都不碰。
///
/// 讀不到、寫不了的留著，下一輪再試。
pub fn settle_intents(
    f: &Faults,
    log: &mut Vec<String>,
    intents: &mut Intents,
    stores: &mut [&mut FakeStore],
) -> Result<(), Stop> {
    let keys: Vec<(String, StagingId)> = intents.open.keys().cloned().collect();
    for key in keys {
        let intent = intents.open[&key].clone();
        let Some(store) = stores.iter_mut().find(|s| s.name == key.0) else {
            continue;
        };
        let staged = match soft(f, log, store.stat_staged(&key.1))? {
            Some(x) => x,
            None => continue,
        };
        if let Some(sfp) = staged {
            let cur = match soft(f, log, store.stat(&intent.path))? {
                Some(x) => x,
                None => continue,
            };
            let roll_forward = cur.is_none() && sfp.compare(&intent.expected) == Match::Same;
            let done = if roll_forward {
                soft(f, log, store.commit(&key.1, &intent.path))?
            } else {
                soft(f, log, store.discard_staged(&key.1))?
            };
            if done.is_none() {
                continue;
            }
        }
        match step(f, "intent close") {
            Ok(()) => {
                intents.open.remove(&key);
            }
            Err(Stop::Crash) => return Err(Stop::Crash),
            Err(Stop::Fail(_)) => continue,
        }
    }
    Ok(())
}

/// 一組同步（本機側、雲端側、基準、樞紐）。
pub struct Ctx<'a> {
    pub tag: &'static str,
    pub local: &'a mut FakeStore,
    pub remote: &'a mut FakeStore,
    pub base: &'a mut BTreeMap<String, Baseline>,
    pub hub: Option<&'a mut Hub<FlakyJournal>>,
    pub faults: &'a Faults,
    pub log: &'a mut Vec<String>,
    pub problems: &'a mut BTreeMap<String, Problem>,
    pub intents: &'a mut Intents,
    /// 只給「測試的測試」用：關掉前提複查，確認測試抓得到這個缺陷。
    pub skip_precheck: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Executed,
    /// 前提和規劃時不同，跳過，留待下一輪。
    SkippedStale,
    /// 這個路徑有沒結案的傳輸意圖，先不動。
    Blocked,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    pub rounds: u64,
    pub aborted: u64,
    /// 大量變動保險絲跳了、整輪沒動的次數。
    pub halted: u64,
    /// 守門員擋下來等二次確認的項目數（累計）。
    pub held_back: u64,
    /// 真正動到檔案、基準或樞紐紀錄的項目數（問題回報不算）。
    pub real_actions: u64,
    pub skipped_stale: u64,
    pub blocked: u64,
    pub soft_failures: u64,
    pub moved_out: u64,
    pub recoveries: u64,
}

/// 這一項執行後會不會改動狀態。`plan_round` 不會列出（None, 無效果）的項目，
/// 所以列出來的非問題項目一定會改點什麼（動作、基準或樞紐紀錄）。
pub fn is_real(p: &Planned) -> bool {
    !matches!(p.decision.action, Action::Problem(_))
}

/// 把一項執行結果記進統計。崩潰則原樣丟回去。
pub fn tally(
    stats: &mut Stats,
    log: &mut Vec<String>,
    it: &Planned,
    r: Result<Outcome, Stop>,
) -> Result<(), Stop> {
    match r {
        Ok(Outcome::Executed) => {
            if is_real(it) {
                stats.real_actions += 1;
            }
            Ok(())
        }
        Ok(Outcome::SkippedStale) => {
            stats.skipped_stale += 1;
            Ok(())
        }
        Ok(Outcome::Blocked) => {
            stats.blocked += 1;
            Ok(())
        }
        Err(Stop::Crash) => Err(Stop::Crash),
        Err(Stop::Fail(m)) => {
            stats.soft_failures += 1;
            log.push(format!("失敗 {}: {m}", it.path));
            Ok(())
        }
    }
}

pub fn exec(ctx: &mut Ctx, p: &Planned) -> Result<Outcome, Stop> {
    let path = p.path.as_str();
    let f = ctx.faults;

    // 0. 沒結案的傳輸意圖：先不動。
    if ctx
        .intents
        .blocks(path, [ctx.local.name.as_str(), ctx.remote.name.as_str()])
    {
        return Ok(Outcome::Blocked);
    }

    // 0.5 名字擠在一起（同名多份、只差大小寫…）只是回報，不動任何東西。
    // 它是掃描當下的事實，不靠 stat 複查——而且同名多份的路徑 stat 本來就回 `Ambiguous`。
    // 下一輪重新掃描，擠不擠自然會更新。
    if let Action::Problem(pr @ Problem::NameCollision) = &p.decision.action {
        ctx.problems.insert(path.to_string(), *pr);
        return Ok(Outcome::Executed);
    }

    // 1. 前提複查（compare-and-swap）。
    let cur_l = ck(f, ctx.local.stat(path))?;
    let cur_r = ck(f, ctx.remote.stat(path))?;
    let cur_h = ctx.hub.as_ref().and_then(|h| h.state(path));
    if !ctx.skip_precheck
        && (cur_l != p.seen_local || cur_r != p.seen_remote || cur_h != p.seen_hub)
    {
        ctx.log.push(format!(
            "[{}] {path}: 前提已變，跳過 {:?}",
            ctx.tag, p.decision.action
        ));
        return Ok(Outcome::SkippedStale);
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
            ctx.problems.insert(path.to_string(), *pr);
            return Ok(Outcome::Executed);
        }
        Action::UploadLocalKeepRemoteOld | Action::ReuploadLocalOverDelete | Action::UploadNew => {
            verified = Some(transfer(ctx, path, true, p.seen_remote.as_ref())?)
        }
        Action::DownloadRemoteRecycleLocalOld
        | Action::RedownloadRemoteOverDelete
        | Action::DownloadNew => {
            verified = Some(transfer(ctx, path, false, p.seen_local.as_ref())?)
        }
        Action::RecycleLocal => ck(f, ctx.local.recycle(path, p.seen_local.as_ref()))?,
        Action::RecycleRemote => ck(f, ctx.remote.recycle(path, p.seen_remote.as_ref()))?,
    }

    // 3. 樞紐效果（先於基準）。
    if let Some(h) = ctx.hub.as_mut() {
        ck(f, h.apply_effect(path, p.decision.effect))?;
    }

    // 4. 基準（用驗證過的指紋）。
    match a {
        Action::UploadLocalKeepRemoteOld
        | Action::ReuploadLocalOverDelete
        | Action::UploadNew
        | Action::DownloadRemoteRecycleLocalOld
        | Action::RedownloadRemoteOverDelete
        | Action::DownloadNew => {
            step(f, "baseline write")?;
            let (local, remote) = verified.expect("傳輸動作一定有驗證結果");
            ctx.base
                .insert(path.to_string(), Baseline { local, remote });
        }
        Action::UpdateBaselineOnly | Action::PairSetBaseline => {
            step(f, "baseline write")?;
            match (&p.seen_local, &p.seen_remote) {
                (Some(l), Some(r)) => {
                    ctx.base.insert(
                        path.to_string(),
                        Baseline {
                            local: l.clone(),
                            remote: r.clone(),
                        },
                    );
                }
                _ => return Err(Stop::Fail(format!("{path}: 記基準時有一側不在"))),
            }
        }
        Action::RecycleLocal | Action::RecycleRemote | Action::DropBaseline => {
            step(f, "baseline clear")?;
            ctx.base.remove(path);
        }
        Action::None | Action::Problem(_) => {}
    }
    Ok(Outcome::Executed)
}

/// 傳輸：來源讀出 → 登記意圖 → 寫暫存檔 → 驗證 → 舊版進回收 → 放到正式路徑 → 結案。
/// `up`＝本機→雲端。回傳（本機側指紋，雲端側指紋），皆為傳輸當下驗證過的——
/// 基準記這兩份，不事後再看一次。
fn transfer(
    ctx: &mut Ctx,
    path: &str,
    up: bool,
    seen_dst: Option<&Fingerprint>,
) -> Result<(Fingerprint, Fingerprint), Stop> {
    let f = ctx.faults;
    let (src, dst): (&mut FakeStore, &mut FakeStore) = if up {
        (&mut *ctx.local, &mut *ctx.remote)
    } else {
        (&mut *ctx.remote, &mut *ctx.local)
    };
    let src_fp = ck(f, src.stat(path))?.ok_or_else(|| Stop::Fail(format!("{path}: 來源不見了")))?;
    let bytes = ck(f, src.read(path))?;
    // 讀的當中來源不能被改。
    if ck(f, src.stat(path))?.as_ref() != Some(&src_fp) {
        return Err(Stop::Fail(format!("{path}: 傳輸中來源被改動")));
    }

    step(f, "intent open")?;
    let id = StagingId::from_serial(ctx.intents.next_serial);
    ctx.intents.next_serial += 1;
    let key = (dst.name.clone(), id);
    ctx.intents.open.insert(
        key.clone(),
        Intent {
            path: path.to_string(),
            expected: src_fp.clone(),
        },
    );

    ck(f, dst.stage(&id, &bytes, src_fp.mtime))?;
    let staged_fp = ck(f, dst.stat_staged(&id))?
        .ok_or_else(|| Stop::Fail(format!("{path}: 暫存檔寫完卻不在")))?;
    if src_fp.compare(&staged_fp) == Match::Different {
        // 壞的在暫存檔上，正式路徑沒被碰過。
        ck(f, dst.discard_staged(&id))?;
        step(f, "intent close")?;
        ctx.intents.open.remove(&key);
        return Err(Stop::Fail(format!("{path}: 傳完驗證不符")));
    }
    // 舊版先留。只搬規劃時看過的那一版：傳輸這幾分鐘裡使用者若又改了它，就不動它，
    // 這一項失敗，下一輪兩邊都改了會被當成衝突回報。
    ck(f, dst.recycle(path, seen_dst))?;
    match dst.commit(&id, path) {
        Ok(()) => {}
        Err(StoreError::AlreadyExists) => {
            // 舊版進回收之後，使用者又在那裡建了新檔：不動它，暫存檔留給收拾程序丟掉，
            // 新檔下一輪當成使用者的修改正常處理。
            return Err(Stop::Fail(format!("{path}: 正式路徑上有新檔，不覆蓋")));
        }
        Err(e) => return ck(f, Err::<(Fingerprint, Fingerprint), _>(e)),
    }
    step(f, "intent close")?;
    ctx.intents.open.remove(&key);
    Ok(if up {
        (src_fp, staged_fp)
    } else {
        (staged_fp, src_fp)
    })
}
