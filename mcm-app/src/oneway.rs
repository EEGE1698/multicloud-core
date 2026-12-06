//! 單向同步：鏡像、鏡像更新、更新、自訂。兩邊（本機或雲端，任意組合）各列一次，照規則決定每個項目怎麼做。
//!
//! - 鏡像：B 變得跟 A 一樣——A 有 B 沒有的複製過去；兩邊不同的以 A 為準（B 的舊版進回收區）；
//!   B 多出來的放進回收區。
//! - 鏡像更新：同鏡像，但 B 那份比 A 新的不動（列出來給你看）。
//! - 更新：只加不刪——A 新增的、A 比較新的複製到 B；B 多出來的、B 比較新的都不動。
//! - 自訂：「只有 A 有」「只有 B 有」「A 比較新」「B 比較新」「不同但分不出新舊」五種情況各自選怎麼做。
//!
//! 安全：沒有刪除（多出來的＝放進回收區）；取代＝舊版先進回收區，而且只取代比對時看到的那一版；
//! 「保險絲」：一次要把一邊一半以上的檔案放進回收區或取代（10 個檔案以上），或來源是空的，就整輪不動，
//! 等你看過、按「確認並同步」才做——這通常是選錯資料夾、外接碟沒接上、雲端暫時列不出來。

use crate::fsops::{self, Stamp, PARTIAL_PREFIX, RECYCLE_DIR};
use crate::jobs::JobCtx;
use crate::loc::{display, fs_path, Loc};
use crate::pairs::{FailRow, Group, ProblemRow, RunSummary, TripRow};
use crate::rclone::Rclone;
use crate::remote;
use crate::settings::now_secs;
use crate::xfer::{self, FileJob};
use mcm::ignore::IgnoreRules;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// 雙向（三方比較，記得上次同步的樣子）。
    #[default]
    TwoWay,
    Mirror,
    MirrorUpdate,
    Update,
    Custom,
}

impl SyncMode {
    pub fn label(self) -> &'static str {
        match self {
            SyncMode::TwoWay => "雙向",
            SyncMode::Mirror => "鏡像",
            SyncMode::MirrorUpdate => "鏡像更新",
            SyncMode::Update => "更新",
            SyncMode::Custom => "自訂",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    CopyToB,
    CopyToA,
    RecycleA,
    RecycleB,
    Skip,
}

/// 五種情況各自怎麼做。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    pub only_a: Act,
    pub only_b: Act,
    pub a_newer: Act,
    pub b_newer: Act,
    /// 內容不同但修改時間分不出誰新（或雲端沒有修改時間）。
    pub differ: Act,
}

impl Rules {
    pub fn for_mode(mode: SyncMode, custom: Option<&Rules>) -> Option<Rules> {
        use Act::*;
        Some(match mode {
            SyncMode::TwoWay => return None,
            SyncMode::Mirror => Rules {
                only_a: CopyToB,
                only_b: RecycleB,
                a_newer: CopyToB,
                b_newer: CopyToB,
                differ: CopyToB,
            },
            SyncMode::MirrorUpdate => Rules {
                only_a: CopyToB,
                only_b: RecycleB,
                a_newer: CopyToB,
                b_newer: Skip,
                differ: Skip,
            },
            SyncMode::Update => Rules {
                only_a: CopyToB,
                only_b: Skip,
                a_newer: CopyToB,
                b_newer: Skip,
                differ: Skip,
            },
            SyncMode::Custom => *custom?,
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        use Act::*;
        if !matches!(self.only_a, CopyToB | RecycleA | Skip) {
            return Err("「只有 A 有」只能選：複製到 B、A 那份放進回收區、不動".into());
        }
        if !matches!(self.only_b, CopyToA | RecycleB | Skip) {
            return Err("「只有 B 有」只能選：複製到 A、B 那份放進回收區、不動".into());
        }
        for a in [self.a_newer, self.b_newer, self.differ] {
            if !matches!(a, CopyToB | CopyToA | Skip) {
                return Err("「兩邊都有但不同」只能選：以 A 為準、以 B 為準、不動".into());
            }
        }
        Ok(())
    }
}

/// 一邊的一個項目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FMeta {
    pub size: u64,
    pub mtime: Option<i64>,
    pub is_dir: bool,
    /// rclone 的雜湊名稱 → 小寫十六進位。
    pub hashes: BTreeMap<String, String>,
}

impl FMeta {
    pub fn stamp(&self) -> Stamp {
        Stamp {
            size: self.size,
            mtime: self.mtime,
        }
    }
}

/// 一邊的全部內容（相對路徑用 `/`）。
#[derive(Clone, Debug, Default)]
pub struct Tree {
    pub entries: BTreeMap<String, FMeta>,
    pub warnings: Vec<String>,
    /// 修改時間可信（本機、多數雲端）。
    pub mtime_ok: bool,
}

impl Tree {
    pub fn files(&self) -> usize {
        self.entries.values().filter(|m| !m.is_dir).count()
    }
}

/// 兩邊都有的檔案比較結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp {
    Same,
    ANewer,
    BNewer,
    Differ,
}

const TOLERANCE: i64 = 2;

/// 只靠清單資訊比（不讀內容）：大小不同一定不同；有共同雜湊看雜湊；否則看修改時間。
/// 回傳 `None`＝大小相同、沒有共同雜湊、修改時間又不一樣——要算雜湊才知道。
pub fn quick_cmp(a: &FMeta, b: &FMeta, mtime_ok: bool) -> Option<Cmp> {
    let by_time = || match (a.mtime, b.mtime) {
        (Some(x), Some(y)) if mtime_ok && x > y + TOLERANCE => Cmp::ANewer,
        (Some(x), Some(y)) if mtime_ok && y > x + TOLERANCE => Cmp::BNewer,
        _ => Cmp::Differ,
    };
    if a.size != b.size {
        return Some(by_time());
    }
    let mut common = false;
    for (k, ha) in &a.hashes {
        if let Some(hb) = b.hashes.get(k) {
            if ha != hb {
                return Some(by_time());
            }
            common = true;
        }
    }
    if common {
        return Some(Cmp::Same);
    }
    if !mtime_ok {
        // 至少一邊沒有可信的修改時間：大小相同就當相同（沒有更多證據）。
        return Some(Cmp::Same);
    }
    match (a.mtime, b.mtime) {
        (Some(x), Some(y)) if x.abs_diff(y) <= TOLERANCE as u64 => Some(Cmp::Same),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepKind {
    MkdirA,
    MkdirB,
    /// 複製到 B；`replace`＝B 現在那份（先進回收區）。
    CopyAB { replace: Option<Stamp> },
    CopyBA { replace: Option<Stamp> },
    /// 放進回收區；資料夾整個一起（`expect`＝檔案比對時的樣子，資料夾是 `None`）。
    RecycleA { expect: Option<Stamp>, dir: bool },
    RecycleB { expect: Option<Stamp>, dir: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub rel: String,
    pub kind: StepKind,
    pub size: u64,
    /// 這一步會「拿掉」幾個檔案（回收資料夾＝底下的檔案數；取代＝1）。
    pub removes: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// 照規則不動的不同檔案（例如鏡像更新裡 B 比較新的）。
    pub kept: Vec<(String, &'static str)>,
    pub problems: Vec<ProblemRow>,
}


fn under(rel: &str, dirs: &BTreeSet<String>) -> bool {
    let mut p = rel;
    while let Some((up, _)) = p.rsplit_once('/') {
        if dirs.contains(up) {
            return true;
        }
        p = up;
    }
    false
}

/// 規劃。`cmp_full` 只在清單資訊不夠時才呼叫（要讀內容算雜湊）。
pub fn plan(a: &Tree, b: &Tree, rules: &Rules, cmp_full: &mut dyn FnMut(&str, &FMeta, &FMeta) -> Cmp) -> Plan {
    use Act::*;
    let mtime_ok = a.mtime_ok && b.mtime_ok;
    let mut out = Plan::default();
    let paths: BTreeSet<&String> = a.entries.keys().chain(b.entries.keys()).collect();
    let mut recycled_a: BTreeSet<String> = BTreeSet::new();
    let mut recycled_b: BTreeSet<String> = BTreeSet::new();
    let files_under = |t: &Tree, dir: &str| -> usize {
        let pre = format!("{dir}/");
        t.entries.iter().filter(|(p, m)| !m.is_dir && p.starts_with(&pre)).count()
    };
    for rel in paths {
        let (ma, mb) = (a.entries.get(rel), b.entries.get(rel));
        if under(rel, &recycled_a) || under(rel, &recycled_b) {
            continue;
        }
        match (ma, mb) {
            (Some(x), Some(y)) if x.is_dir && y.is_dir => {}
            (Some(x), Some(y)) if x.is_dir != y.is_dir => out.problems.push(ProblemRow {
                path: rel.clone(),
                code: "type_conflict".into(),
                reason: "一邊是資料夾、另一邊是檔案：沒有動，請自己整理成一樣".into(),
                a: (!x.is_dir).then(|| x.stamp()),
                b: (!y.is_dir).then(|| y.stamp()),
            }),
            (Some(x), None) => match rules.only_a {
                CopyToB if x.is_dir => out.steps.push(Step { rel: rel.clone(), kind: StepKind::MkdirB, size: 0, removes: 0 }),
                CopyToB => out.steps.push(Step { rel: rel.clone(), kind: StepKind::CopyAB { replace: None }, size: x.size, removes: 0 }),
                RecycleA => {
                    let removes = if x.is_dir { files_under(a, rel) } else { 1 };
                    if x.is_dir {
                        recycled_a.insert(rel.clone());
                    }
                    out.steps.push(Step {
                        rel: rel.clone(),
                        kind: StepKind::RecycleA { expect: (!x.is_dir).then(|| x.stamp()), dir: x.is_dir },
                        size: 0,
                        removes,
                    });
                }
                _ => {
                    if !x.is_dir {
                        out.kept.push((rel.clone(), "only_a"));
                    }
                }
            },
            (None, Some(y)) => match rules.only_b {
                CopyToA if y.is_dir => out.steps.push(Step { rel: rel.clone(), kind: StepKind::MkdirA, size: 0, removes: 0 }),
                CopyToA => out.steps.push(Step { rel: rel.clone(), kind: StepKind::CopyBA { replace: None }, size: y.size, removes: 0 }),
                RecycleB => {
                    let removes = if y.is_dir { files_under(b, rel) } else { 1 };
                    if y.is_dir {
                        recycled_b.insert(rel.clone());
                    }
                    out.steps.push(Step {
                        rel: rel.clone(),
                        kind: StepKind::RecycleB { expect: (!y.is_dir).then(|| y.stamp()), dir: y.is_dir },
                        size: 0,
                        removes,
                    });
                }
                _ => {
                    if !y.is_dir {
                        out.kept.push((rel.clone(), "only_b"));
                    }
                }
            },
            (Some(x), Some(y)) => {
                let c = quick_cmp(x, y, mtime_ok).unwrap_or_else(|| cmp_full(rel, x, y));
                let (act, why) = match c {
                    Cmp::Same => continue,
                    Cmp::ANewer => (rules.a_newer, "a_newer"),
                    Cmp::BNewer => (rules.b_newer, "b_newer"),
                    Cmp::Differ => (rules.differ, "differ"),
                };
                match act {
                    CopyToB => out.steps.push(Step {
                        rel: rel.clone(),
                        kind: StepKind::CopyAB { replace: Some(y.stamp()) },
                        size: x.size,
                        removes: 1,
                    }),
                    CopyToA => out.steps.push(Step {
                        rel: rel.clone(),
                        kind: StepKind::CopyBA { replace: Some(x.stamp()) },
                        size: y.size,
                        removes: 1,
                    }),
                    _ => out.kept.push((rel.clone(), why)),
                }
            }
            (None, None) => {}
        }
    }
    // 要建的資料夾：只留「底下不會有檔案被複製進來」的（其他的放檔案時會自動建）。
    let copied_into: BTreeSet<String> = out
        .steps
        .iter()
        .filter(|s| matches!(s.kind, StepKind::CopyAB { .. } | StepKind::CopyBA { .. }))
        .flat_map(|s| {
            let mut v = Vec::new();
            let mut p = s.rel.as_str();
            while let Some((up, _)) = p.rsplit_once('/') {
                v.push(up.to_string());
                p = up;
            }
            v
        })
        .collect();
    out.steps
        .retain(|s| !matches!(s.kind, StepKind::MkdirA | StepKind::MkdirB) || !copied_into.contains(&s.rel));
    out
}

/// 保險絲：一次要拿掉一邊一半以上的檔案（10 個以上才算），或來源整個是空的。
pub fn breaker(plan: &Plan, a: &Tree, b: &Tree) -> Vec<TripRow> {
    let mut out = Vec::new();
    let removes = |side_b: bool| -> usize {
        plan.steps
            .iter()
            .filter(|s| match s.kind {
                StepKind::RecycleB { .. } | StepKind::CopyAB { replace: Some(_) } => side_b,
                StepKind::RecycleA { .. } | StepKind::CopyBA { replace: Some(_) } => !side_b,
                _ => false,
            })
            .map(|s| s.removes)
            .sum()
    };
    for (side, mine, other) in [("B", b, a), ("A", a, b)] {
        let n = removes(side == "B");
        if n == 0 {
            continue;
        }
        let of = mine.files();
        if other.files() == 0 {
            out.push(TripRow {
                side: side.into(),
                kind: "empty_source".into(),
                n,
                of,
            });
        } else if of >= 10 && n * 2 > of {
            out.push(TripRow {
                side: side.into(),
                kind: "mass_recycle".into(),
                n,
                of,
            });
        }
    }
    out
}

// ---------- 讀兩邊 ----------

fn list_local(ctx: &JobCtx, root: &Path, rules: &IgnoreRules) -> Result<Tree, String> {
    let meta = fs::metadata(root).map_err(|e| format!("打不開 {}：{}", display(root), crate::error::io_text(&e)))?;
    if !meta.is_dir() {
        return Err(format!("不是資料夾：{}", display(root)));
    }
    let mut t = Tree {
        mtime_ok: true,
        ..Tree::default()
    };
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        if ctx.is_cancelled() {
            return Err("已取消".into());
        }
        let rd = fs::read_dir(&dir).map_err(|e| {
            // 讀不到不等於不存在：整輪停下來，免得把 B 那份當成「多出來的」放進回收區。
            format!("讀不到 {}：{}（整輪沒有動任何東西）", display(&dir), crate::error::io_text(&e))
        })?;
        for ent in rd {
            let ent = ent.map_err(|e| format!("讀不到 {}：{}", display(&dir), crate::error::io_text(&e)))?;
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with(PARTIAL_PREFIX) || name.starts_with(".mc-staging-") {
                continue;
            }
            let crel = remote::join(&rel, &name);
            let ft = ent
                .file_type()
                .map_err(|e| format!("讀不到 {}：{}", display(&ent.path()), crate::error::io_text(&e)))?;
            if ft.is_symlink() {
                t.warnings.push(format!("{crel}：符號連結／捷徑沒有同步"));
                continue;
            }
            let is_dir = ft.is_dir();
            if rules.is_ignored(&crel, is_dir) {
                continue;
            }
            let m = ent
                .metadata()
                .map_err(|e| format!("讀不到 {}：{}", display(&ent.path()), crate::error::io_text(&e)))?;
            t.entries.insert(
                crel.clone(),
                FMeta {
                    size: if is_dir { 0 } else { m.len() },
                    mtime: fsops::secs(m.modified()),
                    is_dir,
                    hashes: BTreeMap::new(),
                },
            );
            if is_dir {
                stack.push((ent.path(), crel));
            }
        }
    }
    Ok(t)
}

fn list_remote(rc: &Rclone, remote_name: &str, root: &str, rules: &IgnoreRules) -> Result<(Tree, remote::Caps), String> {
    let caps = remote::caps(rc, remote_name).map_err(|e| e.message)?;
    match remote::stat(rc, remote_name, root).map_err(|e| e.message)? {
        Some(i) if i.is_dir => {}
        Some(_) => return Err(format!("不是資料夾：{remote_name}:{root}")),
        None => return Err(format!("找不到：{remote_name}:{root}（整輪沒有動任何東西）")),
    }
    let items = remote::list_items_opt(rc, remote_name, root, true, !caps.is_local && !caps.hashes.is_empty())
        .map_err(|e| format!("{remote_name}:{root} 沒有列成功：{}（整輪沒有動任何東西）", e.message))?;
    let mut t = Tree {
        mtime_ok: caps.mtime_ok,
        ..Tree::default()
    };
    let prefix = if root.is_empty() { String::new() } else { format!("{root}/") };
    let mut ignored_dirs: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut items = items;
    items.sort_by(|x, y| x.path.cmp(&y.path));
    for it in items {
        let rel = it.path.strip_prefix(&prefix).unwrap_or(&it.path).to_string();
        if rel.is_empty() || ignored_dirs.iter().any(|d| rel.starts_with(&format!("{d}/"))) {
            continue;
        }
        if rules.is_ignored(&rel, it.is_dir) {
            if it.is_dir {
                ignored_dirs.push(rel);
            }
            continue;
        }
        if !seen.insert(rel.clone()) {
            // 雲端允許同名多份：看不出是哪一份，這個路徑不動。
            t.warnings.push(format!("{rel}：雲端有好幾個同名的，沒有同步（請先整理成一個）"));
            t.entries.remove(&rel);
            continue;
        }
        t.entries.insert(
            rel,
            FMeta {
                size: it.size.unwrap_or(0),
                mtime: it.mtime,
                is_dir: it.is_dir,
                hashes: it.hashes,
            },
        );
    }
    Ok((t, caps))
}

/// 一邊的根目錄。
#[derive(Clone, Debug)]
pub enum Root {
    Local(PathBuf),
    Remote { remote: String, path: String },
}

impl Root {
    pub fn of(loc: &Loc) -> Result<Root, String> {
        match loc {
            Loc::Local { path } if path.is_empty() => Err("「此電腦」不能當同步資料夾".into()),
            Loc::Local { path } => Ok(Root::Local(fs_path(path))),
            Loc::Remote { remote, path } => Ok(Root::Remote {
                remote: remote.clone(),
                path: path.clone(),
            }),
        }
    }

    fn loc_of(&self, rel: &str) -> Loc {
        match self {
            Root::Local(p) => {
                let mut q = p.clone();
                for c in rel.split('/') {
                    q.push(c);
                }
                Loc::local(display(&q))
            }
            Root::Remote { remote, path } => Loc::Remote {
                remote: remote.clone(),
                path: remote::join(path, rel),
            },
        }
    }

    fn local_file(&self, rel: &str) -> Option<PathBuf> {
        match self {
            Root::Local(p) => {
                let mut q = p.clone();
                for c in rel.split('/') {
                    q.push(c);
                }
                Some(q)
            }
            _ => None,
        }
    }
}

fn list_side(rc: &Rclone, ctx: &JobCtx, root: &Root, rules: &IgnoreRules) -> Result<(Tree, Vec<String>), String> {
    match root {
        Root::Local(p) => Ok((list_local(ctx, p, rules)?, vec!["md5".into(), "sha1".into()])),
        Root::Remote { remote, path } => {
            let (t, caps) = list_remote(rc, remote, path, rules)?;
            Ok((t, caps.hashes))
        }
    }
}

/// 一邊某個檔案的某種雜湊（讀內容算）。
fn hash_of(rc: &Rclone, root: &Root, rel: &str, kind: &str) -> Option<String> {
    match root {
        Root::Local(_) => {
            let p = root.local_file(rel)?;
            if kind == "md5" {
                return md5_hex(&p);
            }
            remote::local_hash(rc, &p, kind)
        }
        Root::Remote { remote, path } => {
            let v = rc
                .rc(
                    "operations/stat",
                    json!({"fs": remote::fs_of(remote), "remote": remote::join(path, rel), "opt": {"showHash": true, "hashTypes": [kind]}}),
                )
                .ok()?;
            v["item"]["Hashes"][kind].as_str().map(str::to_lowercase)
        }
    }
}

fn md5_hex(p: &Path) -> Option<String> {
    use md5::{Digest, Md5};
    use std::io::Read;
    let mut f = fs::File::open(p).ok()?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

// ---------- 執行 ----------

fn group_label(code: &str) -> &'static str {
    match code {
        "a_to_b_new" => "A → B 新增",
        "a_to_b_update" => "A → B 取代（B 的舊版進回收區）",
        "b_to_a_new" => "B → A 新增",
        "b_to_a_update" => "B → A 取代（A 的舊版進回收區）",
        "recycle_a" => "A 那份放進回收區",
        "recycle_b" => "B 多出來的放進回收區",
        "mkdir_a" => "A 建資料夾",
        "mkdir_b" => "B 建資料夾",
        "kept_b_newer" => "沒動：B 那份比較新",
        "kept_a_newer" => "沒動：A 那份比較新",
        "kept_differ" => "沒動：內容不同、分不出新舊",
        "kept_only_a" => "沒動：只有 A 有",
        "kept_only_b" => "沒動：只有 B 有",
        _ => "其他",
    }
}

fn step_code(k: &StepKind) -> &'static str {
    match k {
        StepKind::MkdirA => "mkdir_a",
        StepKind::MkdirB => "mkdir_b",
        StepKind::CopyAB { replace: None } => "a_to_b_new",
        StepKind::CopyAB { replace: Some(_) } => "a_to_b_update",
        StepKind::CopyBA { replace: None } => "b_to_a_new",
        StepKind::CopyBA { replace: Some(_) } => "b_to_a_update",
        StepKind::RecycleA { .. } => "recycle_a",
        StepKind::RecycleB { .. } => "recycle_b",
    }
}

const ORDER: &[&str] = &[
    "a_to_b_new",
    "a_to_b_update",
    "b_to_a_new",
    "b_to_a_update",
    "recycle_b",
    "recycle_a",
    "mkdir_b",
    "mkdir_a",
    "kept_b_newer",
    "kept_a_newer",
    "kept_differ",
    "kept_only_b",
    "kept_only_a",
];

fn groups_of(plan: &Plan) -> Vec<Group> {
    let mut m: BTreeMap<&str, (usize, Vec<String>)> = BTreeMap::new();
    for s in &plan.steps {
        let e = m.entry(step_code(&s.kind)).or_default();
        e.0 += 1;
        if e.1.len() < 1000 {
            e.1.push(s.rel.clone());
        }
    }
    for (p, why) in &plan.kept {
        let code = match *why {
            "b_newer" => "kept_b_newer",
            "a_newer" => "kept_a_newer",
            "differ" => "kept_differ",
            "only_a" => "kept_only_a",
            _ => "kept_only_b",
        };
        let e = m.entry(code).or_default();
        e.0 += 1;
        if e.1.len() < 1000 {
            e.1.push(p.clone());
        }
    }
    let mut out: Vec<Group> = m
        .into_iter()
        .map(|(code, (count, paths))| Group {
            code: code.into(),
            label: group_label(code).into(),
            count,
            paths,
        })
        .collect();
    out.sort_by_key(|g| ORDER.iter().position(|c| *c == g.code).unwrap_or(99));
    out
}

fn ensure_recycle_root(root: &Root) {
    if let Root::Local(p) = root {
        let _ = fs::create_dir_all(p.join(RECYCLE_DIR));
    }
}

/// 只回收「比對時看到的那一版」。
fn recycle_one(rc: &Rclone, root: &Root, rel: &str, expect: Option<Stamp>, stamp: &str) -> Result<(), String> {
    match root {
        Root::Local(_) => {
            let p = root.local_file(rel).ok_or("內部錯誤")?;
            let m = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(crate::error::io_text(&e)),
            };
            if let Some(want) = expect {
                if !m.is_file() || fsops::stamp_of(&m) != want {
                    return Err("比對之後又被改過，沒有動它（下次同步再看）".into());
                }
            }
            fsops::recycle(&p, stamp).map(|_| ())
        }
        Root::Remote { remote, path } => {
            let full = remote::join(path, rel);
            let cur = remote::stat(rc, remote, &full).map_err(|e| e.message)?;
            let Some(cur) = cur else { return Ok(()) };
            if let Some(want) = expect {
                let now = Stamp { size: cur.size.unwrap_or(0), mtime: cur.mtime };
                if cur.is_dir || now != want {
                    return Err("比對之後又被改過，沒有動它（下次同步再看）".into());
                }
            }
            remote::recycle(rc, remote, &full, stamp).map(|_| ()).map_err(|e| e.message)
        }
    }
}

fn mkdir_at(rc: &Rclone, root: &Root, rel: &str) -> Result<(), String> {
    match root {
        Root::Local(_) => fs::create_dir_all(root.local_file(rel).ok_or("內部錯誤")?).map_err(|e| crate::error::io_text(&e)),
        Root::Remote { remote, path } => rc
            .rc("operations/mkdir", json!({"fs": remote::fs_of(remote), "remote": remote::join(path, rel)}))
            .map(|_| ())
            .map_err(|e| e.message),
    }
}

/// 預覽或執行一組單向同步，回傳摘要。
#[allow(clippy::too_many_arguments)]
pub fn run(
    rc: &Rclone,
    ctx: &JobCtx,
    a: &Loc,
    b: &Loc,
    rules: &Rules,
    excludes: &[String],
    apply: bool,
    approve: bool,
    stamp: &str,
    workers: usize,
) -> Result<RunSummary, String> {
    let ra = Root::of(a)?;
    let rb = Root::of(b)?;
    let ignore = IgnoreRules::new(excludes);
    ctx.set_scanning();
    ctx.set_message("列出 A…");
    let (ta, _ka) = list_side(rc, ctx, &ra, &ignore)?;
    ctx.set_message("列出 B…");
    let (tb, _kb) = list_side(rc, ctx, &rb, &ignore)?;
    ctx.set_message("比對中…");
    let mut cmp_full = |rel: &str, x: &FMeta, y: &FMeta| -> Cmp {
        // 大小相同、修改時間不同：算雙方都有的一種雜湊來比（本機只讀這一個檔案）。
        let mtime_ok = ta.mtime_ok && tb.mtime_ok;
        let by_time = || match (x.mtime, y.mtime) {
            (Some(p), Some(q)) if mtime_ok && p > q + TOLERANCE => Cmp::ANewer,
            (Some(p), Some(q)) if mtime_ok && q > p + TOLERANCE => Cmp::BNewer,
            _ => Cmp::Differ,
        };
        let kinds: Vec<String> = match (&ra, &rb) {
            (Root::Local(_), Root::Local(_)) => vec!["md5".into()],
            (Root::Local(_), Root::Remote { .. }) => y.hashes.keys().cloned().collect(),
            (Root::Remote { .. }, Root::Local(_)) => x.hashes.keys().cloned().collect(),
            _ => x.hashes.keys().filter(|k| y.hashes.contains_key(*k)).cloned().collect(),
        };
        for k in kinds {
            let ha = x.hashes.get(&k).cloned().or_else(|| hash_of(rc, &ra, rel, &k));
            let hb = y.hashes.get(&k).cloned().or_else(|| hash_of(rc, &rb, rel, &k));
            if let (Some(ha), Some(hb)) = (ha, hb) {
                return if ha == hb { Cmp::Same } else { by_time() };
            }
        }
        by_time()
    };
    let p = plan(&ta, &tb, rules, &mut cmp_full);
    let mut s = RunSummary {
        at: now_secs(),
        applied: false,
        status: String::new(),
        message: None,
        groups: groups_of(&p),
        records_only: 0,
        problems: p.problems.clone(),
        failures: Vec::new(),
        skipped: 0,
        held_back: 0,
        warnings: ta.warnings.iter().map(|w| format!("A：{w}")).chain(tb.warnings.iter().map(|w| format!("B：{w}"))).collect(),
        leftovers: Vec::new(),
        halted: Vec::new(),
        recovered: Vec::new(),
    };
    let trips = breaker(&p, &ta, &tb);
    if !trips.is_empty() && !approve {
        s.status = "halted".into();
        s.halted = trips;
        ctx.set_message("");
        return Ok(s);
    }
    let has_work = !p.steps.is_empty();
    if !apply || !has_work {
        s.status = if !s.problems.is_empty() {
            "problems"
        } else if has_work {
            "done"
        } else {
            "in_sync"
        }
        .into();
        ctx.set_message("");
        return Ok(s);
    }
    // ---- 動手 ----
    s.applied = true;
    let (err_before, _) = ctx.errors();
    let copies: Vec<&Step> = p
        .steps
        .iter()
        .filter(|s| matches!(s.kind, StepKind::CopyAB { .. } | StepKind::CopyBA { .. }))
        .collect();
    let bytes: u64 = copies.iter().map(|s| s.size).sum();
    let others = p.steps.len() - copies.len();
    ctx.set_totals((copies.len() + others) as u64, bytes);
    ctx.set_running();
    ctx.set_message("同步中…");
    if p.steps.iter().any(|s| matches!(s.kind, StepKind::RecycleA { .. } | StepKind::CopyBA { replace: Some(_) })) {
        ensure_recycle_root(&ra);
    }
    if p.steps.iter().any(|s| matches!(s.kind, StepKind::RecycleB { .. } | StepKind::CopyAB { replace: Some(_) })) {
        ensure_recycle_root(&rb);
    }
    // 1. 資料夾
    for st in p.steps.iter().filter(|s| matches!(s.kind, StepKind::MkdirA | StepKind::MkdirB)) {
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        let root = if st.kind == StepKind::MkdirA { &ra } else { &rb };
        if let Err(m) = mkdir_at(rc, root, &st.rel) {
            ctx.error(&st.rel, &format!("建不了資料夾：{m}"));
        }
        ctx.file_done();
    }
    // 2. 放進回收區
    for st in &p.steps {
        let (root, expect) = match &st.kind {
            StepKind::RecycleA { expect, .. } => (&ra, *expect),
            StepKind::RecycleB { expect, .. } => (&rb, *expect),
            _ => continue,
        };
        if ctx.checkpoint().is_err() {
            return Err("已取消".into());
        }
        ctx.set_current(&root.loc_of(&st.rel).display());
        if let Err(m) = recycle_one(rc, root, &st.rel, expect, stamp) {
            ctx.error(&root.loc_of(&st.rel).display(), &m);
        }
        ctx.file_done();
    }
    // 3. 複製（取代＝舊版先進回收區）
    let jobs: Vec<FileJob> = copies
        .iter()
        .map(|st| {
            let (src, dst, replace) = match &st.kind {
                StepKind::CopyAB { replace } => (&ra, &rb, *replace),
                StepKind::CopyBA { replace } => (&rb, &ra, *replace),
                _ => unreachable!(),
            };
            FileJob {
                src: src.loc_of(&st.rel),
                dst: dst.loc_of(&st.rel),
                size: st.size,
                replace,
            }
        })
        .collect();
    xfer::run_file_jobs(rc, ctx, jobs, stamp, workers)?;
    let (errs, _) = ctx.errors();
    s.failures = errs
        .into_iter()
        .skip(err_before.len())
        .map(|e| FailRow {
            path: e.path,
            message: e.message,
        })
        .collect();
    s.status = if !s.problems.is_empty() || !s.failures.is_empty() {
        "problems"
    } else {
        "done"
    }
    .into();
    ctx.set_message("");
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: u64, mtime: i64) -> FMeta {
        FMeta {
            size,
            mtime: Some(mtime),
            is_dir: false,
            hashes: BTreeMap::new(),
        }
    }

    fn dir() -> FMeta {
        FMeta {
            size: 0,
            mtime: Some(0),
            is_dir: true,
            hashes: BTreeMap::new(),
        }
    }

    fn tree(items: &[(&str, FMeta)]) -> Tree {
        Tree {
            entries: items.iter().map(|(p, m)| (p.to_string(), m.clone())).collect(),
            warnings: Vec::new(),
            mtime_ok: true,
        }
    }

    fn kinds(p: &Plan) -> Vec<(String, &'static str)> {
        p.steps.iter().map(|s| (s.rel.clone(), step_code(&s.kind))).collect()
    }

    fn never(_: &str, _: &FMeta, _: &FMeta) -> Cmp {
        panic!("不該需要讀內容");
    }

    #[test]
    fn quick_compare_rules() {
        let a = file(10, 1000);
        assert_eq!(quick_cmp(&a, &file(10, 1001), true), Some(Cmp::Same));
        assert_eq!(quick_cmp(&a, &file(11, 900), true), Some(Cmp::ANewer));
        assert_eq!(quick_cmp(&a, &file(11, 2000), true), Some(Cmp::BNewer));
        assert_eq!(quick_cmp(&a, &file(10, 2000), true), None, "大小同、時間不同：要讀內容");
        assert_eq!(quick_cmp(&a, &file(10, 2000), false), Some(Cmp::Same), "沒有修改時間：大小同就當相同");
        assert_eq!(quick_cmp(&a, &file(11, 2000), false), Some(Cmp::Differ));
        let mut h1 = file(10, 1000);
        h1.hashes.insert("md5".into(), "aa".into());
        let mut h2 = file(10, 5000);
        h2.hashes.insert("md5".into(), "aa".into());
        assert_eq!(quick_cmp(&h1, &h2, true), Some(Cmp::Same), "雜湊相同就相同，不管時間");
        h2.hashes.insert("md5".into(), "bb".into());
        assert_eq!(quick_cmp(&h1, &h2, true), Some(Cmp::BNewer));
    }

    #[test]
    fn mirror_copies_replaces_and_recycles_extras() {
        let a = tree(&[("a.txt", file(1, 100)), ("d", dir()), ("d/x", file(2, 100)), ("same", file(3, 100)), ("new_in_b", file(4, 100))]);
        let b = tree(&[("same", file(3, 100)), ("new_in_b", file(5, 200)), ("old", file(1, 1)), ("gone", dir()), ("gone/y", file(1, 1)), ("gone/z", file(1, 1))]);
        let p = plan(&a, &b, &Rules::for_mode(SyncMode::Mirror, None).unwrap(), &mut never);
        assert_eq!(
            kinds(&p),
            vec![
                ("a.txt".to_string(), "a_to_b_new"),
                ("d/x".to_string(), "a_to_b_new"),
                ("gone".to_string(), "recycle_b"),
                ("new_in_b".to_string(), "a_to_b_update"),
                ("old".to_string(), "recycle_b"),
            ],
            "資料夾 d 底下有檔案要複製，不另外建；gone 整個資料夾一次回收，底下的不重複"
        );
        let gone = p.steps.iter().find(|s| s.rel == "gone").unwrap();
        assert_eq!(gone.removes, 2);
    }

    #[test]
    fn mirror_update_keeps_newer_destination_files() {
        let a = tree(&[("f", file(1, 100))]);
        let b = tree(&[("f", file(2, 500))]);
        let p = plan(&a, &b, &Rules::for_mode(SyncMode::MirrorUpdate, None).unwrap(), &mut never);
        assert!(p.steps.is_empty());
        assert_eq!(p.kept, vec![("f".to_string(), "b_newer")]);
        let p = plan(&a, &b, &Rules::for_mode(SyncMode::Mirror, None).unwrap(), &mut never);
        assert_eq!(kinds(&p), vec![("f".to_string(), "a_to_b_update")]);
    }

    #[test]
    fn update_never_recycles() {
        let a = tree(&[("n", file(1, 100))]);
        let b = tree(&[("extra", file(1, 1)), ("dir", dir())]);
        let p = plan(&a, &b, &Rules::for_mode(SyncMode::Update, None).unwrap(), &mut never);
        assert_eq!(kinds(&p), vec![("n".to_string(), "a_to_b_new")]);
        assert_eq!(p.kept, vec![("extra".to_string(), "only_b")]);
    }

    #[test]
    fn empty_folders_are_created_and_type_conflicts_are_problems() {
        let a = tree(&[("empty", dir()), ("e2", dir()), ("e2/deep", dir()), ("clash", dir())]);
        let b = tree(&[("clash", file(1, 1))]);
        let p = plan(&a, &b, &Rules::for_mode(SyncMode::Mirror, None).unwrap(), &mut never);
        assert_eq!(
            kinds(&p),
            vec![("e2".to_string(), "mkdir_b"), ("e2/deep".to_string(), "mkdir_b"), ("empty".to_string(), "mkdir_b")]
        );
        assert_eq!(p.problems.len(), 1);
        assert_eq!(p.problems[0].code, "type_conflict");
    }

    #[test]
    fn content_is_read_only_when_needed() {
        let a = tree(&[("f", file(5, 100))]);
        let b = tree(&[("f", file(5, 900))]);
        let mut called = 0;
        let p = plan(&a, &b, &Rules::for_mode(SyncMode::Mirror, None).unwrap(), &mut |_, _, _| {
            called += 1;
            Cmp::Same
        });
        assert_eq!(called, 1);
        assert!(p.steps.is_empty(), "內容一樣就不傳");
    }

    #[test]
    fn custom_rules_are_validated_and_followed() {
        let r = Rules {
            only_a: Act::CopyToB,
            only_b: Act::CopyToA,
            a_newer: Act::CopyToB,
            b_newer: Act::CopyToA,
            differ: Act::Skip,
        };
        r.validate().unwrap();
        let bad = Rules { only_a: Act::CopyToA, ..r };
        assert!(bad.validate().is_err());
        let a = tree(&[("x", file(1, 100)), ("both", file(1, 100))]);
        let b = tree(&[("y", file(1, 100)), ("both", file(2, 900))]);
        let p = plan(&a, &b, &r, &mut never);
        assert_eq!(
            kinds(&p),
            vec![("both".to_string(), "b_to_a_update"), ("x".to_string(), "a_to_b_new"), ("y".to_string(), "b_to_a_new")]
        );
        assert_eq!(Rules::for_mode(SyncMode::Custom, None), None);
    }

    #[test]
    fn breaker_trips_on_mass_recycle_or_empty_source() {
        let mirror = Rules::for_mode(SyncMode::Mirror, None).unwrap();
        // A 是空的：B 的全部會被回收 → 跳
        let a = tree(&[]);
        let b = tree(&[("x", file(1, 1))]);
        let p = plan(&a, &b, &mirror, &mut never);
        let t = breaker(&p, &a, &b);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].kind, "empty_source");
        // 20 個裡回收 11 個 → 跳；回收 10 個（剛好一半）→ 不跳
        let mk = |n: usize| -> Vec<(String, FMeta)> { (0..n).map(|i| (format!("f{i:02}"), file(1, 1))).collect() };
        let bt = Tree { entries: mk(20).into_iter().collect(), warnings: vec![], mtime_ok: true };
        let at11 = Tree { entries: mk(9).into_iter().collect(), warnings: vec![], mtime_ok: true };
        let at10 = Tree { entries: mk(10).into_iter().collect(), warnings: vec![], mtime_ok: true };
        let t = breaker(&plan(&at11, &bt, &mirror, &mut never), &at11, &bt);
        assert_eq!(t.len(), 1, "{t:?}");
        assert_eq!((t[0].n, t[0].of), (11, 20));
        assert!(breaker(&plan(&at10, &bt, &mirror, &mut never), &at10, &bt).is_empty());
        // 檔案少於 10 個不檢查比例
        let small_b = Tree { entries: mk(5).into_iter().collect(), warnings: vec![], mtime_ok: true };
        let small_a = Tree { entries: mk(1).into_iter().collect(), warnings: vec![], mtime_ok: true };
        assert!(breaker(&plan(&small_a, &small_b, &mirror, &mut never), &small_a, &small_b).is_empty());
    }
}
