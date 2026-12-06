//! 即時同步：看著「即時」那幾組的本機資料夾，有變動就記下時間；排程每 5 秒問一次「哪幾組已經安靜夠久了」。
//!
//! - 回收區、暫存檔的變動不算（那是程式自己的）。
//! - 同步剛跑完的幾秒內的變動不算（多半是同步自己寫的）。
//! - 雲端那一邊沒有變動通知：靠排程每 15 分鐘看一次（見 `schedule`）。

use crate::loc::Loc;
use crate::pairs::PairRec;
use crate::schedule::Schedule;
use crate::settings::now_secs;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    /// 組代號 → （看著的資料夾，監看器）。
    watches: HashMap<String, (Vec<PathBuf>, RecommendedWatcher)>,
    /// 最後一次變動的時間。
    dirty: HashMap<String, i64>,
    /// 這個時間之前的變動不算。
    quiet_until: HashMap<String, i64>,
    /// 看不了的資料夾（給介面顯示）。
    errors: HashMap<String, String>,
}

#[derive(Clone, Default)]
pub struct Watcher {
    inner: Arc<Mutex<State>>,
}

fn ours(p: &Path) -> bool {
    p.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == crate::fsops::RECYCLE_DIR || s.starts_with(crate::fsops::PARTIAL_PREFIX) || s.starts_with(".mc-staging-")
    })
}

impl Watcher {
    pub fn new() -> Watcher {
        Watcher::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 依目前的同步清單調整：「即時」而且沒暫停的組，看它本機的那幾邊。
    pub fn refresh(&self, pairs: &[PairRec]) {
        let want: HashMap<String, Vec<PathBuf>> = pairs
            .iter()
            .filter(|r| r.schedule == Schedule::Realtime && !r.paused)
            .map(|r| {
                let dirs: Vec<PathBuf> = [r.loc_a(), r.loc_b()]
                    .into_iter()
                    .filter_map(|l| match l {
                        Loc::Local { path } if !path.is_empty() => Some(crate::loc::fs_path(&path)),
                        _ => None,
                    })
                    .collect();
                (r.id.clone(), dirs)
            })
            .filter(|(_, d)| !d.is_empty())
            .collect();
        // 監看器在鎖外面才丟掉（丟掉時可能要等它的執行緒，那條執行緒可能正在等這把鎖）。
        let mut drop_later = Vec::new();
        let mut st = self.lock();
        let stale: Vec<String> = st
            .watches
            .iter()
            .filter(|(id, (dirs, _))| want.get(*id) != Some(dirs))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some(w) = st.watches.remove(&id) {
                drop_later.push(w);
            }
            st.dirty.remove(&id);
            st.errors.remove(&id);
        }
        for (id, dirs) in want {
            if st.watches.contains_key(&id) {
                continue;
            }
            let inner = Arc::clone(&self.inner);
            let wid = id.clone();
            let handler = move |res: notify::Result<Event>| {
                let Ok(ev) = res else { return };
                if matches!(ev.kind, EventKind::Access(_)) || ev.paths.iter().all(|p| ours(p)) {
                    return;
                }
                let now = now_secs();
                let mut st = inner.lock().unwrap_or_else(|e| e.into_inner());
                if st.quiet_until.get(&wid).map(|t| now < *t).unwrap_or(false) {
                    return;
                }
                st.dirty.insert(wid.clone(), now);
            };
            match notify::recommended_watcher(handler) {
                Ok(mut w) => {
                    let mut err = None;
                    for d in &dirs {
                        if let Err(e) = w.watch(d, RecursiveMode::Recursive) {
                            err = Some(format!("看不了 {}：{e}", crate::loc::display(d)));
                        }
                    }
                    if let Some(e) = err {
                        st.errors.insert(id.clone(), e);
                    }
                    st.watches.insert(id, (dirs, w));
                }
                Err(e) => {
                    st.errors.insert(id, format!("沒辦法監看資料夾：{e}"));
                }
            }
        }
        drop(st);
        drop(drop_later);
    }

    /// 已經安靜 `settle` 秒的組（拿出來就清掉，下次有新變動才會再出現）。
    pub fn settled(&self, now: i64, settle: i64) -> Vec<String> {
        let mut st = self.lock();
        let ready: Vec<String> = st
            .dirty
            .iter()
            .filter(|(_, t)| now - **t >= settle)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ready {
            st.dirty.remove(id);
        }
        ready
    }

    /// 這個時間之前的變動不算（同步剛寫完的）。
    pub fn quiet(&self, id: &str, until: i64) {
        let mut st = self.lock();
        st.quiet_until.insert(id.to_string(), until);
        st.dirty.remove(id);
    }

    /// 看著的組（測試、介面用）與錯誤。
    pub fn status(&self) -> (Vec<String>, HashMap<String, String>) {
        let st = self.lock();
        let mut ids: Vec<String> = st.watches.keys().cloned().collect();
        ids.sort();
        (ids, st.errors.clone())
    }

    /// 測試用：直接標記有變動。
    pub fn touch(&self, id: &str, at: i64) {
        self.lock().dirty.insert(id.to_string(), at);
    }
}
