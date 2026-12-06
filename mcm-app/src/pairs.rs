//! 同步配對：在介面上建立「A 資料夾 ⇄ B 資料夾」，預覽、同步、處理待處理問題。
//!
//! 同步本身完全交給 `mcm` 的執行器（同一套崩潰測試過的流程），狀態資料夾和命令列共用，
//! 所以同一組用命令列跑過、再用介面跑，記得的是同一份基準；兩邊同時跑會被鎖擋下來。

use crate::error::ApiError;
use crate::fsops::{self, stamp_of, Stamp};
use crate::jobs::{CancelToken, JobCtx};
use crate::loc::{display, fs_path, Loc};
use crate::oneway::{self, Act, Rules, SyncMode};
use crate::cloudstore::{kinds_for, RcloneStore};
use crate::rclone::Rclone;
use crate::remote;
use mcm::backend::{Backend, SystemClock};
use mcm::engine::{local_guard, Session};
use mcm::ignore::IgnoreRules;
use mcm::localfs::LocalStore;
use mcm::state::{PairConfig, State, StateLock};
use std::sync::Arc;
use sync_core::model::HashKind;
use crate::schedule::{Schedule, CATCH_UP_DELAY_SECS};
use crate::settings::{now_secs, save_json};
use mcm::engine::{Halt, ItemOutcome, Probe, RoundReport};
use mcm::pairsetup::{self, canonical_dir, pair_id};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use sync_core::sync::breaker::{Side as TripSide, TripKind};
use sync_core::sync::decision::{Action, Problem};
use sync_core::sync::round::Abort;

const MAX_PATHS: usize = 1000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Group {
    pub code: String,
    pub label: String,
    pub count: usize,
    pub paths: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProblemRow {
    pub path: String,
    pub code: String,
    pub reason: String,
    pub a: Option<Stamp>,
    pub b: Option<Stamp>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FailRow {
    pub path: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TripRow {
    pub side: String,
    pub kind: String,
    pub n: usize,
    pub of: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RunSummary {
    pub at: i64,
    pub applied: bool,
    /// in_sync／done／problems／halted／aborted／failed。
    pub status: String,
    pub message: Option<String>,
    pub groups: Vec<Group>,
    pub records_only: usize,
    pub problems: Vec<ProblemRow>,
    pub failures: Vec<FailRow>,
    pub skipped: usize,
    pub held_back: usize,
    pub warnings: Vec<String>,
    pub leftovers: Vec<String>,
    pub halted: Vec<TripRow>,
    pub recovered: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PairRec {
    pub id: String,
    /// 顯示用（本機路徑，或「帳號:路徑」）。
    pub a: String,
    pub b: String,
    /// 位置（舊版只有本機路徑時是 `None`，用 `a`／`b`）。
    #[serde(default)]
    pub a_loc: Option<Loc>,
    #[serde(default)]
    pub b_loc: Option<Loc>,
    #[serde(default)]
    pub mode: SyncMode,
    /// 自訂模式的規則。
    #[serde(default)]
    pub rules: Option<Rules>,
    #[serde(default)]
    pub excludes: Vec<String>,
    pub created: i64,
    #[serde(default)]
    pub last: Option<RunSummary>,
    #[serde(default)]
    pub schedule: Schedule,
    /// 錯過的排程：程式一開就補跑。
    #[serde(default = "yes")]
    pub catch_up: bool,
    /// 排程暫停（手動還是可以跑）。
    #[serde(default)]
    pub paused: bool,
    /// 下一次自動執行的時間。
    #[serde(default)]
    pub next_run: Option<i64>,
}

impl PairRec {
    pub fn loc_a(&self) -> Loc {
        self.a_loc.clone().unwrap_or_else(|| Loc::local(self.a.clone()))
    }

    pub fn loc_b(&self) -> Loc {
        self.b_loc.clone().unwrap_or_else(|| Loc::local(self.b.clone()))
    }

    /// 這一組會寫入（複製進去、放進回收區）哪幾邊。
    pub fn writes(&self) -> (bool, bool) {
        writes_of(self.mode, self.rules.as_ref())
    }
}

fn writes_of(mode: SyncMode, rules: Option<&Rules>) -> (bool, bool) {
    match Rules::for_mode(mode, rules) {
        None => (true, true),
        Some(r) => {
            let all = [r.only_a, r.only_b, r.a_newer, r.b_newer, r.differ];
            (
                all.iter().any(|a| matches!(a, Act::CopyToA | Act::RecycleA)),
                all.iter().any(|a| matches!(a, Act::CopyToB | Act::RecycleB)),
            )
        }
    }
}

/// 兩個位置重疊（一樣，或一個包著另一個）。
pub fn overlaps(x: &Loc, y: &Loc) -> bool {
    match (x, y) {
        (Loc::Local { path: a }, Loc::Local { path: b }) => {
            let (a, b) = (fs_path(a), fs_path(b));
            a.starts_with(&b) || b.starts_with(&a)
        }
        (Loc::Remote { remote: ra, path: a }, Loc::Remote { remote: rb, path: b }) => {
            let inside = |x: &str, y: &str| y.is_empty() || x == y || x.starts_with(&format!("{y}/"));
            ra == rb && (inside(a, b) || inside(b, a))
        }
        _ => false,
    }
}

/// 新增一組同步的內容（位置已經整理好：本機是存在的資料夾的正式路徑，雲端路徑已清理）。
#[derive(Clone, Debug)]
pub struct NewPair {
    pub a: Loc,
    pub b: Loc,
    pub mode: SyncMode,
    pub rules: Option<Rules>,
    pub excludes: Vec<String>,
    pub schedule: Schedule,
    pub catch_up: bool,
}

/// 修改一組同步（沒給的欄位不動）。
#[derive(Deserialize, Clone, Debug, Default)]
pub struct PairPatch {
    pub mode: Option<SyncMode>,
    pub rules: Option<Rules>,
    pub excludes: Option<Vec<String>>,
    pub schedule: Option<Schedule>,
    pub catch_up: Option<bool>,
    pub paused: Option<bool>,
}

/// 有雲端的雙向同步的代號（跟本機雙向、單向的代號分開）。
fn cloud_twoway_id(a: &str, b: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(format!("twoway\0{a}\0{b}").as_bytes());
    d.iter().take(8).map(|x| format!("{x:02x}")).collect()
}

/// 單向同步的代號（A、B 的顯示文字算出來的，跟雙向的代號分開）。
fn oneway_id(a: &str, b: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(format!("oneway\0{a}\0{b}").as_bytes());
    d.iter().take(8).map(|x| format!("{x:02x}")).collect()
}

pub fn action_code(a: &Action) -> &'static str {
    match a {
        Action::UploadNew => "a_to_b_new",
        Action::UploadLocalKeepRemoteOld => "a_to_b_update",
        Action::ReuploadLocalOverDelete => "a_to_b_restore",
        Action::DownloadNew => "b_to_a_new",
        Action::DownloadRemoteRecycleLocalOld => "b_to_a_update",
        Action::RedownloadRemoteOverDelete => "b_to_a_restore",
        Action::RecycleLocal => "recycle_a",
        Action::RecycleRemote => "recycle_b",
        _ => "other",
    }
}

pub fn problem_code(p: &Problem) -> &'static str {
    match p {
        Problem::BothChangedDiffer => "both_changed",
        Problem::NoBaselineDiffer => "no_baseline_differ",
        Problem::HashUncertain => "hash_uncertain",
        Problem::NameCollision => "name_collision",
        Problem::BadLocalName(_) => "bad_local_name",
    }
}

fn side_name(s: TripSide) -> &'static str {
    match s {
        TripSide::Local => "A",
        TripSide::Remote => "B",
    }
}

/// 同步的一邊（本機資料夾或雲端資料夾）。
#[derive(Clone, Debug)]
enum Side {
    Local(PathBuf),
    Remote { remote: String, root: String },
}

impl Side {
    fn of(loc: &Loc) -> Side {
        match loc {
            Loc::Local { path } => Side::Local(fs_path(path)),
            Loc::Remote { remote, path } => Side::Remote {
                remote: remote.clone(),
                root: path.clone(),
            },
        }
    }

    fn stamp(&self, rc: &Rclone, rel: &str) -> Option<Stamp> {
        match self {
            Side::Local(root) => stamp_at(root, rel),
            Side::Remote { remote, root } => remote::stat(rc, remote, &remote::join(root, rel))
                .ok()
                .flatten()
                .filter(|i| !i.is_dir)
                .map(|i| Stamp {
                    size: i.size.unwrap_or(0),
                    mtime: i.mtime,
                }),
        }
    }
}

fn stamp_at(root: &Path, rel: &str) -> Option<Stamp> {
    let mut p = root.to_path_buf();
    for c in rel.split('/') {
        p.push(c);
    }
    fs::symlink_metadata(&p)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| stamp_of(&m))
}

/// 把幾輪的報告整理成介面要的摘要（跟命令列的輸出同一套判斷）。
pub fn summarize(reps: &[RoundReport], a_root: &Path, b_root: &Path) -> RunSummary {
    summarize_with(reps, &|side, p| stamp_at(if side == "A" { a_root } else { b_root }, p))
}

/// 同上；`stamp(邊, 路徑)` 查那一邊的檔案現在的樣子（雲端那一邊用 rclone 查）。
pub fn summarize_with(reps: &[RoundReport], stamp: &dyn Fn(&str, &str) -> Option<Stamp>) -> RunSummary {
    let mut s = RunSummary {
        at: now_secs(),
        applied: reps.last().map(|r| r.applied).unwrap_or(false),
        status: String::new(),
        message: None,
        groups: Vec::new(),
        records_only: 0,
        problems: Vec::new(),
        failures: Vec::new(),
        skipped: 0,
        held_back: 0,
        warnings: Vec::new(),
        leftovers: Vec::new(),
        halted: Vec::new(),
        recovered: Vec::new(),
    };
    let Some(last) = reps.last() else {
        s.status = "failed".into();
        return s;
    };
    if let Some(ab) = &last.aborted {
        let (side, why) = match ab {
            Abort::LocalScanFailed(e) => ("A", e),
            Abort::RemoteScanFailed(e) => ("B", e),
        };
        s.status = "aborted".into();
        s.message = Some(format!(
            "{side} 側沒有掃描成功，整輪停下來，沒有動任何東西：{why}（讀不到不等於檔案被刪了；修好之後再跑一次）"
        ));
        return s;
    }
    if !last.halted.is_empty() {
        s.status = "halted".into();
        for t in &last.halted {
            let (kind, n, of) = match t.kind {
                TripKind::MassVanish { vanished, prior } => ("vanish", vanished, prior),
                TripKind::AllChanged { changed, present } => ("all_changed", changed, present),
            };
            s.halted.push(TripRow {
                side: side_name(t.side).into(),
                kind: kind.into(),
                n,
                of,
            });
        }
        return s;
    }
    let mut groups: BTreeMap<(u8, &'static str), (String, Vec<String>, usize)> = BTreeMap::new();
    for r in reps {
        for it in &r.items {
            let counted = match it.outcome {
                ItemOutcome::Done => r.applied,
                ItemOutcome::Planned => !r.applied,
                _ => false,
            };
            if !counted {
                continue;
            }
            match mcm::cli::action_label(&it.action) {
                Some((order, label)) => {
                    let e = groups
                        .entry((order, action_code(&it.action)))
                        .or_insert_with(|| (label.to_string(), Vec::new(), 0));
                    e.2 += 1;
                    if e.1.len() < MAX_PATHS {
                        e.1.push(it.path.clone());
                    }
                }
                None => {
                    if matches!(
                        it.action,
                        Action::UpdateBaselineOnly | Action::PairSetBaseline | Action::DropBaseline
                    ) {
                        s.records_only += 1;
                    }
                }
            }
        }
        s.recovered.extend(r.recovered.iter().cloned());
    }
    s.groups = groups
        .into_iter()
        .map(|((_, code), (label, paths, count))| Group {
            code: code.into(),
            label,
            count,
            paths,
        })
        .collect();
    for (p, why) in &last.problems {
        s.problems.push(ProblemRow {
            path: p.clone(),
            code: problem_code(why).into(),
            reason: mcm::cli::problem_text(why),
            a: stamp("A", p),
            b: stamp("B", p),
        });
    }
    for it in &last.items {
        match &it.outcome {
            ItemOutcome::Failed(m) => s.failures.push(FailRow {
                path: it.path.clone(),
                message: m.clone(),
            }),
            ItemOutcome::SkippedStale | ItemOutcome::Blocked => s.skipped += 1,
            _ => {}
        }
    }
    s.held_back = last.held_back.len();
    s.warnings = last.warnings.clone();
    s.leftovers = last.leftovers.clone();
    s.status = if !s.problems.is_empty() || !s.failures.is_empty() {
        "problems"
    } else if s.groups.is_empty() && s.records_only == 0 {
        "in_sync"
    } else {
        "done"
    }
    .into();
    s
}

/// 取消＝在下一個會改動東西的步驟之前停下來，跟崩潰一樣（崩潰掃描測過：任何一步停下都不丟資料）。
struct CancelProbe(CancelToken);

impl Probe for CancelProbe {
    fn step(&self, _what: &str) -> Result<(), String> {
        if self.0.is_cancelled() {
            Err("已取消".into())
        } else {
            Ok(())
        }
    }
    fn crashed(&self) -> bool {
        self.0.is_cancelled()
    }
}

pub struct PairStore {
    path: PathBuf,
    state_base: Option<PathBuf>,
    recs: Mutex<Vec<PairRec>>,
    /// 同一組不同時跑兩個工作（狀態鎖也會擋，這裡先擋給比較好懂的訊息）。
    running: Mutex<Vec<String>>,
}

impl PairStore {
    pub fn open(config_dir: &Path, state_base: Option<PathBuf>) -> PairStore {
        let path = config_dir.join("pairs.json");
        let recs = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<PairRec>>(&b).ok())
            .unwrap_or_default();
        PairStore {
            path,
            state_base,
            recs: Mutex::new(recs),
            running: Mutex::new(Vec::new()),
        }
    }

    fn recs(&self) -> std::sync::MutexGuard<'_, Vec<PairRec>> {
        self.recs.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn list(&self) -> Vec<PairRec> {
        self.recs().clone()
    }

    pub fn get(&self, id: &str) -> Option<PairRec> {
        self.recs().iter().find(|r| r.id == id).cloned()
    }

    fn save(&self, recs: &[PairRec]) -> Result<(), ApiError> {
        save_json(&self.path, &recs)
            .map_err(|e| ApiError::new("io", format!("同步清單存不進去：{e}")))
    }

    fn state_dir(&self, a: &Path, b: &Path) -> Option<PathBuf> {
        self.state_base
            .as_ref()
            .map(|base| base.join("pairs").join(pair_id(a, b)))
    }

    /// 跟其他組有沒有衝突：兩組「都會寫入」的那一邊不能重疊（雙向＝兩邊都會寫入）。
    /// 只讀不寫的那一邊可以共用——例如同一個資料夾鏡像到兩個地方，或 A→B 之後再 B→C 接力。
    fn check_overlap(&self, recs: &[PairRec], skip: Option<&str>, a: &Loc, b: &Loc, writes: (bool, bool)) -> Result<(), ApiError> {
        for r in recs.iter().filter(|r| Some(r.id.as_str()) != skip) {
            let (ra, rb) = (r.loc_a(), r.loc_b());
            let (rwa, rwb) = r.writes();
            let mine = [(a, writes.0), (b, writes.1)];
            let theirs = [(&ra, rwa), (&rb, rwb)];
            for (x, xw) in mine {
                for (y, yw) in theirs {
                    if xw && yw && overlaps(x, y) {
                        return Err(ApiError::new(
                            "overlap",
                            format!(
                                "{} 和另一組同步（{} → {}）的資料夾重疊；會被寫入的資料夾不能同時屬於兩組同步，也不能一組包著另一組",
                                x.display(),
                                r.a,
                                r.b
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn check_schedule(&self, recs: &[PairRec], id: &str, sched: &Schedule) -> Result<(), ApiError> {
        sched.validate().map_err(|m| ApiError::new("bad_schedule", m))?;
        if let Schedule::After { pair } = sched {
            // 接在誰之後：那一組要存在，而且不能繞回自己。
            let mut cur = pair.clone();
            for _ in 0..=recs.len() {
                if cur == id {
                    return Err(ApiError::new("bad_schedule", "「接在另一組之後」繞成一圈了"));
                }
                let Some(r) = recs.iter().find(|r| r.id == cur) else {
                    if cur == *pair {
                        return Err(ApiError::new("bad_schedule", "要接在後面的那一組不存在"));
                    }
                    break;
                };
                match &r.schedule {
                    Schedule::After { pair: p } => cur = p.clone(),
                    _ => break,
                }
            }
        }
        Ok(())
    }

    pub fn add(&self, np: NewPair) -> Result<PairRec, ApiError> {
        let usage = |e: pairsetup::SetupError| ApiError::new("bad_pair", e.message());
        if let Some(r) = &np.rules {
            r.validate().map_err(|m| ApiError::new("bad_rules", m))?;
        }
        if np.mode == SyncMode::Custom && np.rules.is_none() {
            return Err(ApiError::new("bad_rules", "自訂模式要設定規則"));
        }
        let both_local = matches!((&np.a, &np.b), (Loc::Local { .. }, Loc::Local { .. }));
        let (id, a_text, b_text) = if np.mode == SyncMode::TwoWay && both_local {
            let (Loc::Local { path: pa }, Loc::Local { path: pb }) = (&np.a, &np.b) else {
                unreachable!()
            };
            let a_root = canonical_dir(pa, "A").map_err(usage)?;
            let b_root = canonical_dir(pb, "B").map_err(usage)?;
            (pair_id(&a_root, &b_root), display(&a_root), display(&b_root))
        } else if np.mode == SyncMode::TwoWay {
            let (at, bt) = (np.a.display(), np.b.display());
            if overlaps(&np.a, &np.b) {
                return Err(ApiError::new("bad_pair", "A 和 B 不能是同一個資料夾，也不能一個包著另一個"));
            }
            (cloud_twoway_id(&at, &bt), at, bt)
        } else {
            let (at, bt) = (np.a.display(), np.b.display());
            if overlaps(&np.a, &np.b) {
                return Err(ApiError::new("bad_pair", "A 和 B 不能是同一個資料夾，也不能一個包著另一個"));
            }
            (oneway_id(&at, &bt), at, bt)
        };
        let writes = writes_of(np.mode, np.rules.as_ref());
        {
            let recs = self.recs();
            if recs.iter().any(|r| r.id == id || (r.a == a_text && r.b == b_text)) {
                return Err(ApiError::new("exists", "已經有這一組同步了"));
            }
            self.check_overlap(&recs, None, &np.a, &np.b, writes)?;
            self.check_schedule(&recs, &id, &np.schedule)?;
        }
        if np.mode == SyncMode::TwoWay && both_local {
            // 檢查兩個資料夾與狀態資料夾、寫入這一組的設定（拿一下鎖就放開）。
            let sd = self.state_dir(&fs_path(&a_text), &fs_path(&b_text));
            let prepared = pairsetup::prepare(&a_text, &b_text, &np.excludes, sd.as_deref()).map_err(usage)?;
            drop(prepared);
        }
        let now = now_secs();
        let rec = PairRec {
            id,
            a: a_text,
            b: b_text,
            a_loc: Some(np.a),
            b_loc: Some(np.b),
            mode: np.mode,
            rules: if np.mode == SyncMode::Custom { np.rules } else { None },
            excludes: np.excludes,
            created: now,
            last: None,
            next_run: np.schedule.next_after(now),
            schedule: np.schedule,
            catch_up: np.catch_up,
            paused: false,
        };
        let mut recs = self.recs();
        recs.push(rec.clone());
        self.save(&recs)?;
        Ok(rec)
    }

    /// 修改模式、規則、排除、排程。A、B 不能改（要改就移除再新增）。
    pub fn update(&self, id: &str, patch: PairPatch) -> Result<PairRec, ApiError> {
        let mut recs = self.recs();
        let Some(cur) = recs.iter().find(|r| r.id == id).cloned() else {
            return Err(ApiError::new("not_found", "找不到這一組同步"));
        };
        let mut next = cur.clone();
        if let Some(m) = patch.mode {
            next.mode = m;
        }
        if let Some(r) = patch.rules {
            r.validate().map_err(|m| ApiError::new("bad_rules", m))?;
            next.rules = Some(r);
        }
        if next.mode != SyncMode::Custom {
            next.rules = None;
        } else if next.rules.is_none() {
            return Err(ApiError::new("bad_rules", "自訂模式要設定規則"));
        }
        if let Some(x) = patch.excludes {
            next.excludes = x;
        }
        if let Some(c) = patch.catch_up {
            next.catch_up = c;
        }
        if let Some(p) = patch.paused {
            next.paused = p;
        }
        let both_local = matches!((next.loc_a(), next.loc_b()), (Loc::Local { .. }, Loc::Local { .. }));
        if next.mode == SyncMode::TwoWay && cur.mode != SyncMode::TwoWay && matches!(next.loc_a(), Loc::Remote { .. }) && !matches!(next.loc_b(), Loc::Remote { .. }) {
            return Err(ApiError::new(
                "bad_pair",
                "雙向同步時本機那一邊要當 A：請移除這一組，再把本機資料夾填在 A 新增一次",
            ));
        }
        if next.writes() != cur.writes() {
            self.check_overlap(&recs, Some(id), &next.loc_a(), &next.loc_b(), next.writes())?;
        }
        if let Some(sc) = patch.schedule {
            self.check_schedule(&recs, id, &sc)?;
            if sc != next.schedule {
                next.next_run = sc.next_after(now_secs());
            }
            next.schedule = sc;
        }
        if both_local && next.mode == SyncMode::TwoWay && (next.excludes != cur.excludes || cur.mode != SyncMode::TwoWay) {
            let usage = |e: pairsetup::SetupError| ApiError::new("bad_pair", e.message());
            let sd = self.state_dir(&fs_path(&next.a), &fs_path(&next.b));
            let prepared = pairsetup::prepare(&next.a, &next.b, &next.excludes, sd.as_deref()).map_err(usage)?;
            drop(prepared);
        }
        if let Some(r) = recs.iter_mut().find(|r| r.id == id) {
            *r = next.clone();
        }
        self.save(&recs)?;
        Ok(next)
    }

    /// 到時間該自動跑的（不含暫停的、正在跑的）。
    pub fn due(&self, now: i64) -> Vec<String> {
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.recs()
            .iter()
            .filter(|r| !r.paused && r.schedule.is_timed() && !running.contains(&r.id))
            .filter(|r| r.next_run.map(|t| t <= now).unwrap_or(false))
            .map(|r| r.id.clone())
            .collect()
    }

    /// 排程啟動了這一組：算下一次（從現在算，免得積了好幾次一直補）。
    pub fn advance(&self, id: &str, now: i64) {
        let mut recs = self.recs();
        if let Some(r) = recs.iter_mut().find(|r| r.id == id) {
            r.next_run = r.schedule.next_after(now);
        }
        let _ = self.save(&recs);
    }

    /// 程式剛開：錯過的排程補跑（稍等一下）或跳到下一次。
    pub fn catch_up(&self, now: i64) {
        let mut recs = self.recs();
        let mut changed = false;
        for r in recs.iter_mut().filter(|r| r.schedule.is_timed()) {
            match r.next_run {
                Some(t) if t < now => {
                    r.next_run = if r.catch_up {
                        Some(now + CATCH_UP_DELAY_SECS)
                    } else {
                        r.schedule.next_after(now)
                    };
                    changed = true;
                }
                None => {
                    r.next_run = r.schedule.next_after(now);
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            let _ = self.save(&recs);
        }
    }

    /// 設定成「接在 `id` 之後」的那幾組。
    pub fn followers(&self, id: &str) -> Vec<String> {
        self.recs()
            .iter()
            .filter(|r| !r.paused && matches!(&r.schedule, Schedule::After { pair } if pair == id))
            .map(|r| r.id.clone())
            .collect()
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|x| x == id)
    }

    fn log_path(&self, id: &str) -> PathBuf {
        let safe: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        self.path
            .parent()
            .unwrap_or(Path::new("."))
            .join("logs")
            .join(format!("{safe}.jsonl"))
    }

    /// 執行紀錄：每次跑完加一行。
    pub fn log_run(&self, id: &str, trigger: &str, apply: bool, result: &Result<RunSummary, String>) {
        let line = match result {
            Ok(s) => json!({
                "at": now_secs(),
                "trigger": trigger,
                "applied": s.applied,
                "preview": !apply,
                "status": s.status,
                "message": s.message,
                "groups": s.groups.iter().map(|g| json!({"code": g.code, "label": g.label, "count": g.count})).collect::<Vec<_>>(),
                "problems": s.problems.len(),
                "failures": s.failures.len(),
                "failed": s.failures.iter().take(20).map(|f| json!({"path": f.path, "message": f.message})).collect::<Vec<_>>(),
                "halted": s.halted,
            }),
            Err(m) => json!({
                "at": now_secs(),
                "trigger": trigger,
                "applied": false,
                "preview": !apply,
                "status": "failed",
                "message": m,
                "groups": [],
                "problems": 0,
                "failures": 0,
            }),
        };
        let p = self.log_path(id);
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
    }

    /// 最近的執行紀錄（新的在前）。
    pub fn read_log(&self, id: &str, limit: usize) -> Vec<Value> {
        let Ok(text) = fs::read_to_string(self.log_path(id)) else {
            return Vec::new();
        };
        let mut out: Vec<Value> = text
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str(l).ok())
            .take(limit)
            .collect();
        out.shrink_to_fit();
        out
    }

    /// 只是從清單拿掉（同步紀錄與兩邊的檔案都不動；之後再加回來，記得的基準還在）。
    pub fn remove(&self, id: &str) -> Result<(), ApiError> {
        let mut recs = self.recs();
        let before = recs.len();
        recs.retain(|r| r.id != id);
        if recs.len() == before {
            return Err(ApiError::new("not_found", "找不到這一組同步"));
        }
        self.save(&recs)
    }

    fn set_last(&self, id: &str, s: &RunSummary) {
        let mut recs = self.recs();
        if let Some(r) = recs.iter_mut().find(|r| r.id == id) {
            r.last = Some(s.clone());
        }
        let _ = self.save(&recs);
    }

    fn begin(&self, id: &str) -> Result<RunGuard<'_>, String> {
        let mut r = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if r.iter().any(|x| x == id) {
            return Err("這一組正在跑另一個工作，等它結束再試".into());
        }
        r.push(id.to_string());
        Ok(RunGuard {
            store: self,
            id: id.to_string(),
        })
    }

    /// 預覽（`apply=false`）或同步。結果存成這一組的「上次結果」，也回傳給工作。
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &self,
        ctx: &JobCtx,
        id: &str,
        apply: bool,
        approve: bool,
        rc: &Arc<Rclone>,
        stamp: &str,
        workers: usize,
    ) -> Result<RunSummary, String> {
        let rec = self.get(id).ok_or("找不到這一組同步")?;
        let _g = self.begin(id)?;
        if rec.mode != SyncMode::TwoWay {
            let rules = Rules::for_mode(rec.mode, rec.rules.as_ref()).ok_or("自訂模式沒有規則")?;
            let s = oneway::run(rc, ctx, &rec.loc_a(), &rec.loc_b(), &rules, &rec.excludes, apply, approve, stamp, workers)?;
            self.set_last(id, &s);
            return Ok(s);
        }
        if !matches!((rec.loc_a(), rec.loc_b()), (Loc::Local { .. }, Loc::Local { .. })) {
            return self.run_cloud_twoway(ctx, &rec, apply, approve, rc);
        }
        ctx.set_message(if apply { "同步中" } else { "比對中" });
        let a_root = canonical_dir(&rec.a, "A").map_err(|e| e.message().to_string())?;
        let b_root = canonical_dir(&rec.b, "B").map_err(|e| e.message().to_string())?;
        let sd = self.state_dir(&a_root, &b_root);
        let pair = pairsetup::prepare(&rec.a, &rec.b, &rec.excludes, sd.as_deref())
            .map_err(|e| e.message().to_string())?;
        let mut session = pair
            .session_with_probe(Rc::new(CancelProbe(ctx.cancel_token())))
            .map_err(|e| e.message().to_string())?;
        if approve {
            session.guard.approve_next_round();
        }
        let result = session.run(apply, if apply { mcm::cli::DEFAULT_ROUNDS } else { 1 });
        let _ = session.a.flush();
        let _ = session.b.flush();
        let reps = match result {
            Ok(r) => r,
            Err(Halt::Crash) => {
                return Err("已取消（中斷的傳輸會在下次同步時先收拾，不會丟資料）".into());
            }
            Err(Halt::Fatal(m)) => {
                return Err(format!("同步紀錄寫不進去，已停止（沒有繼續動檔案）：{m}"));
            }
        };
        let s = summarize(&reps, &pair.a_root, &pair.b_root);
        self.set_last(id, &s);
        ctx.set_message("");
        Ok(s)
    }

    /// 有雲端的雙向同步：同一套執行器，雲端那一邊換成 rclone 後端。
    fn run_cloud_twoway(&self, ctx: &JobCtx, rec: &PairRec, apply: bool, approve: bool, rc: &Arc<Rclone>) -> Result<RunSummary, String> {
        ctx.set_message(if apply { "同步中" } else { "比對中" });
        let base = self
            .state_base
            .clone()
            .or_else(pairsetup::default_state_base)
            .ok_or("找不到存放同步紀錄的位置")?;
        let state_dir = base.join("pairs").join(&rec.id);
        fs::create_dir_all(&state_dir).map_err(|e| format!("建不了同步紀錄資料夾：{e}"))?;
        let rules = IgnoreRules::new(&rec.excludes);
        PairConfig::check_or_init(
            &state_dir,
            &PairConfig {
                version: PairConfig::VERSION,
                a: rec.a.clone(),
                b: rec.b.clone(),
                excludes: rules.user_patterns(),
            },
        )
        .map_err(|e| e.to_string())?;
        let _lock = StateLock::acquire(&state_dir).map_err(|e| e.to_string())?;
        let (la, lb) = (rec.loc_a(), rec.loc_b());
        // 雲端那一邊的雜湊種類；本機那一邊算一樣的，兩邊才比得了內容。
        let caps_kinds = |l: &Loc| -> Result<Option<Vec<HashKind>>, String> {
            match l {
                Loc::Remote { remote, .. } => Ok(Some(kinds_for(&remote::caps(rc, remote).map_err(|e| e.message)?))),
                Loc::Local { .. } => Ok(None),
            }
        };
        let (ka, kb) = (caps_kinds(&la)?, caps_kinds(&lb)?);
        let remote_kinds = ka.clone().or(kb.clone()).filter(|k| !k.is_empty()).unwrap_or_else(|| vec![HashKind::Md5]);
        let mk = |l: &Loc, label: &str, kinds: Option<Vec<HashKind>>, cache: &str| -> Result<Box<dyn Backend>, String> {
            Ok(match l {
                Loc::Local { path } => Box::new(
                    LocalStore::new(label, fs_path(path), remote_kinds.clone(), rules.clone())?
                        .with_cache_file(state_dir.join(cache)),
                ),
                Loc::Remote { remote, path } => Box::new(RcloneStore::new(
                    Arc::clone(rc),
                    remote,
                    path,
                    rules.clone(),
                    kinds.unwrap_or_default(),
                )?),
            })
        };
        let a = mk(&la, "A", ka, "hashcache-a.json")?;
        let b = mk(&lb, "B", kb, "hashcache-b.json")?;
        let a_len = match &la {
            Loc::Local { path } => pairsetup::utf16_len(&fs_path(path)),
            Loc::Remote { .. } => 0,
        };
        let state = State::open(&state_dir).map_err(|e| e.to_string())?;
        let mut session = Session::new(
            a,
            b,
            state,
            local_guard(a_len),
            Rc::new(CancelProbe(ctx.cancel_token())),
            Rc::new(SystemClock),
        );
        if approve {
            session.guard.approve_next_round();
        }
        let result = session.run(apply, if apply { mcm::cli::DEFAULT_ROUNDS } else { 1 });
        let _ = session.a.flush();
        let _ = session.b.flush();
        let reps = match result {
            Ok(r) => r,
            Err(Halt::Crash) => return Err("已取消（中斷的傳輸會在下次同步時先收拾，不會丟資料）".into()),
            Err(Halt::Fatal(m)) => return Err(format!("同步紀錄寫不進去，已停止（沒有繼續動檔案）：{m}")),
        };
        let (sa, sb) = (Side::of(&la), Side::of(&lb));
        let s = summarize_with(&reps, &|side, p| if side == "A" { sa.stamp(rc, p) } else { sb.stamp(rc, p) });
        self.set_last(&rec.id, &s);
        ctx.set_message("");
        Ok(s)
    }

    /// 處理一個待處理問題。只做「一邊的動作」（放進回收區或改名），之後按「同步」完成：
    /// - `keep_a`：B 那份放進 B 的回收區 → 下次同步把 A 的放到 B。
    /// - `keep_b`：反過來。
    /// - `keep_both`：B 那份改名成「名字 (B 時間)」→ 下次同步兩份都會出現在兩邊。
    /// - `rename_a`／`rename_b`：把那一邊的檔案改成 `new_name`（處理 Windows 建不出來的名字或大小寫碰撞）。
    ///
    /// `expect`＝你做決定時看到的那份（大小、時間）；現在不一樣就不動。
    #[allow(clippy::too_many_arguments)]
    pub fn resolve(
        &self,
        rc: &Rclone,
        id: &str,
        path: &str,
        choice: &str,
        new_name: Option<&str>,
        expect: Option<Stamp>,
        stamp: &str,
    ) -> Result<Value, ApiError> {
        let rec = self
            .get(id)
            .ok_or_else(|| ApiError::new("not_found", "找不到這一組同步"))?;
        if rec.mode != SyncMode::TwoWay {
            return Err(ApiError::new(
                "not_two_way",
                "單向同步的問題請自己整理（按「在窗格中打開」），整理好再同步一次",
            ));
        }
        if path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(ApiError::bad_args("路徑不對"));
        }
        let _g = self.begin(id).map_err(|m| ApiError::new("busy", m))?;
        let side = |s: &str| -> Side {
            if s == "a" {
                Side::of(&rec.loc_a())
            } else {
                Side::of(&rec.loc_b())
            }
        };
        let check_expect = |sd: &Side| -> Result<(), ApiError> {
            let now = sd.stamp(rc, path);
            if now.is_none() {
                return Err(ApiError::new("not_found", "那一邊找不到這個檔案（可能已經被處理了）；重新預覽再看"));
            }
            if let Some(want) = expect {
                if now != Some(want) {
                    return Err(ApiError::new(
                        "changed",
                        "這個檔案在你決定之後又被改過，沒有動它；重新預覽再處理",
                    ));
                }
            }
            Ok(())
        };
        match choice {
            "keep_a" | "keep_b" => {
                let other = side(if choice == "keep_a" { "b" } else { "a" });
                check_expect(&other)?;
                match &other {
                    Side::Local(root) => {
                        // 跟同步引擎一樣，放進「那一側」同步根目錄的回收區。
                        let mut p = root.clone();
                        for c in path.split('/') {
                            p.push(c);
                        }
                        fs::create_dir_all(root.join(fsops::RECYCLE_DIR))
                            .map_err(|e| ApiError::io("建不了回收資料夾", &display(root), &e))?;
                        let to = fsops::recycle(&p, stamp).map_err(|m| ApiError::new("io", m))?;
                        Ok(json!({"recycled": display(&to)}))
                    }
                    Side::Remote { remote, root } => {
                        let target = remote::join(root, &remote::join(&format!("{}/{stamp}", fsops::RECYCLE_DIR), path));
                        let free = remote::unused_name(rc, remote, remote::parent_of(&target), remote::name_of(&target))?;
                        remote::move_file(rc, &remote::fs_of(remote), &remote::join(root, path), &remote::fs_of(remote), &free)?;
                        Ok(json!({"recycled": format!("{remote}:{free}")}))
                    }
                }
            }
            "keep_both" => {
                let b = side("b");
                check_expect(&b)?;
                let name = path.rsplit('/').next().unwrap_or(path).to_string();
                let (stem, ext) = match name.rfind('.') {
                    Some(i) if i > 0 => (&name[..i], &name[i..]),
                    _ => (name.as_str(), ""),
                };
                let new = format!("{stem} (B {stamp}){ext}");
                match &b {
                    Side::Local(root) => {
                        let mut p = root.clone();
                        for c in path.split('/') {
                            p.push(c);
                        }
                        let parent = p.parent().ok_or_else(|| ApiError::bad_args("路徑不對"))?.to_path_buf();
                        let mut dst = parent.join(&new);
                        if fs::symlink_metadata(&dst).is_ok() {
                            dst = fsops::free_name(&parent, &new);
                        }
                        fsops::rename_no_replace(&p, &dst).map_err(|e| e.into_api(&display(&p)))?;
                        Ok(json!({"renamed": display(&dst)}))
                    }
                    Side::Remote { remote, root } => {
                        let full = remote::join(root, path);
                        let free = remote::unused_name(rc, remote, remote::parent_of(&full), &new)?;
                        let out = remote::rename(rc, remote, &full, remote::name_of(&free))?;
                        Ok(json!({"renamed": format!("{remote}:{out}")}))
                    }
                }
            }
            "rename_a" | "rename_b" => {
                let sd = side(&choice[7..]);
                check_expect(&sd)?;
                let n = new_name.ok_or_else(|| ApiError::bad_args("要給新名字"))?;
                match &sd {
                    Side::Local(root) => {
                        let mut p = root.clone();
                        for c in path.split('/') {
                            p.push(c);
                        }
                        let out = fsops::rename(&display(&p), n)?;
                        Ok(json!({"renamed": out}))
                    }
                    Side::Remote { remote, root } => {
                        let out = remote::rename(rc, remote, &remote::join(root, path), n)?;
                        Ok(json!({"renamed": format!("{remote}:{out}")}))
                    }
                }
            }
            other => Err(ApiError::bad_args(format!("不認得的處理方式：{other}"))),
        }
    }
}

struct RunGuard<'a> {
    store: &'a PairStore,
    id: String,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.store
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|x| x != &self.id);
    }
}
