//! 整合測試共用的東西：一對真資料夾、手動撥的時鐘、「使用者」的動作、內容盤點。
#![allow(dead_code)]

use mcm::backend::{Backend, Clock};
use mcm::engine::{local_guard, NoProbe, Probe, Session};
use mcm::ignore::IgnoreRules;
use mcm::localfs::LocalStore;
use mcm::state::State;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, UNIX_EPOCH};
use sync_core::model::HashKind;
use sync_core::sync::guard::GuardConfig;

pub mod faulty;

pub struct ManualClock(pub Cell<i64>);

impl ManualClock {
    pub fn new(t: i64) -> Rc<ManualClock> {
        Rc::new(ManualClock(Cell::new(t)))
    }
    pub fn advance(&self, secs: i64) {
        self.0.set(self.0.get() + secs);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> i64 {
        self.0.get()
    }
}

pub struct Fixture {
    pub tmp: tempfile::TempDir,
    pub a: PathBuf,
    pub b: PathBuf,
    pub state: PathBuf,
}

impl Fixture {
    pub fn new() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("A");
        let b = tmp.path().join("B");
        let state = tmp.path().join("state");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        Fixture { tmp, a, b, state }
    }

    pub fn root(&self, side: &str) -> &Path {
        match side {
            "A" => &self.a,
            "B" => &self.b,
            _ => panic!("side"),
        }
    }

    pub fn store(&self, side: &str, label: &str) -> LocalStore {
        LocalStore::new(
            label,
            self.root(side).to_path_buf(),
            vec![HashKind::Md5],
            IgnoreRules::default(),
        )
        .unwrap()
    }

    /// 標準的一對本機資料夾（沒有故障、沒有探針）。
    pub fn session(&self) -> Session {
        self.session_with(
            Box::new(self.store("A", "A")),
            Box::new(self.store("B", "B")),
            local_guard(0),
            Rc::new(NoProbe),
            ManualClock::new(1_000_000),
        )
    }

    pub fn session_with(
        &self,
        a: Box<dyn Backend>,
        b: Box<dyn Backend>,
        guard: GuardConfig,
        probe: Rc<dyn Probe>,
        clock: Rc<dyn Clock>,
    ) -> Session {
        let state = State::open(&self.state).unwrap();
        Session::new(a, b, state, guard, probe, clock)
    }

    // ---- 使用者的動作（直接動檔案系統，不經過同步）----

    pub fn write(&self, side: &str, rel: &str, bytes: &[u8]) {
        write(self.root(side), rel, bytes);
    }
    pub fn read(&self, side: &str, rel: &str) -> Option<Vec<u8>> {
        fs::read(self.root(side).join(rel)).ok()
    }
    pub fn exists(&self, side: &str, rel: &str) -> bool {
        self.root(side).join(rel).is_file()
    }
    pub fn remove(&self, side: &str, rel: &str) {
        fs::remove_file(self.root(side).join(rel)).unwrap();
    }
    pub fn set_mtime(&self, side: &str, rel: &str, secs: u64) {
        set_mtime(self.root(side), rel, secs);
    }
}

pub fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

pub fn set_mtime(root: &Path, rel: &str, secs: u64) {
    let f = OpenOptions::new().write(true).open(root.join(rel)).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// 一個資料夾裡所有檔案的內容（相對路徑 → 位元組）。`with_recycle`＝連回收區一起算（路徑帶著 .mc-recycle/…）。
pub fn files(root: &Path, with_recycle: bool) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let ft = e.file_type().unwrap();
            if ft.is_dir() {
                if name == ".mc-recycle" && prefix.is_empty() && !with_recycle {
                    continue;
                }
                stack.push((e.path(), rel));
            } else if ft.is_file() {
                if name.starts_with(".mc-staging-") {
                    continue;
                }
                out.insert(rel, fs::read(e.path()).unwrap());
            }
        }
    }
    out
}

/// 回收區裡所有被留下的內容（不看路徑）。
pub fn recycled_contents(root: &Path) -> BTreeSet<Vec<u8>> {
    files(root, true)
        .into_iter()
        .filter(|(p, _)| p.starts_with(".mc-recycle/"))
        .map(|(_, c)| c)
        .collect()
}

pub fn live(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    files(root, false)
}
