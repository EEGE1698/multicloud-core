//! 傳輸佇列：每個工作（複製、搬移、放進回收區、同步…）排隊、由背景執行緒跑，可以暫停、繼續、取消，
//! 遇到要你決定的事（目的地已經有同名檔案）就停下來問。進度每 0.25 秒推一次給介面。

use crate::events::EventBus;
use crate::fsops::Stamp;
use crate::settings::now_secs;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub type JobId = u64;

const MAX_WORKERS: usize = 8;
const KEEP_FINISHED: usize = 500;
const KEEP_ERRORS: usize = 200;
const TICK: Duration = Duration::from_millis(250);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Scanning,
    Running,
    Paused,
    Waiting,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn finished(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Failed | JobState::Cancelled
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobError {
    pub path: String,
    pub message: String,
}

/// 停下來問你的事。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Question {
    /// 目前只有 `exists`：目的地已經有同名項目。
    pub kind: String,
    /// 目的地完整路徑。
    pub path: String,
    pub name: String,
    pub src: Option<Stamp>,
    pub dst: Option<Stamp>,
    /// 目的地那個是資料夾（不能拿檔案取代）。
    pub dst_is_dir: bool,
    /// 能不能選「取代」。
    pub can_replace: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Replace,
    Skip,
    KeepBoth,
    Cancel,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Answer {
    pub choice: Choice,
    pub apply_all: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct JobView {
    pub id: JobId,
    pub kind: String,
    pub title: String,
    pub from: Option<String>,
    pub to: Option<String>,
    /// 選了幾個項目（介面顯示「a.txt 等 3 項」用）。
    pub items: usize,
    pub state: JobState,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub files_total: u64,
    pub current: Option<String>,
    /// 位元組／秒。
    pub speed: f64,
    pub errors: Vec<JobError>,
    pub error_count: usize,
    pub question: Option<Question>,
    pub created: i64,
    pub finished: Option<i64>,
    /// 目前階段或最後的結果說明。
    pub message: Option<String>,
    pub result: Option<Value>,
    pub retryable: bool,
    /// 每改一次加一。事件可能晚到：介面只接受版本不比手上舊的，免得舊的「進行中」蓋掉「完成」。
    pub rev: u64,
}

/// 工作的描述（顯示在傳輸面板上）。
#[derive(Clone, Debug)]
pub struct JobMeta {
    pub kind: String,
    pub title: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub items: usize,
    pub retryable: bool,
}

#[derive(Debug)]
pub struct Cancelled;

#[derive(Clone)]
pub struct CancelToken(Arc<Job>);

impl CancelToken {
    pub fn is_cancelled(&self) -> bool {
        self.0.ctl.cancel.load(Ordering::Acquire)
    }
}

pub type Task = Box<dyn FnOnce(&JobCtx) -> Result<Option<Value>, String> + Send>;

struct Ctl {
    pause: AtomicBool,
    cancel: AtomicBool,
    answer: Mutex<Option<Answer>>,
    cv: Condvar,
    /// 暫停前的狀態（好幾條執行緒同時停在暫停點時，只記第一個看到的）。
    resume_to: Mutex<JobState>,
}

struct Job {
    id: JobId,
    /// 不排隊：不受「同時工作數」限制（登入、下載並開啟這種你正在等的小事）。
    urgent: bool,
    task: Mutex<Option<Task>>,
    view: Mutex<JobView>,
    ctl: Ctl,
    dirty: AtomicBool,
    /// 上次計算速度時的（位元組，時間）。
    rate: Mutex<(u64, Instant)>,
}

impl Job {
    fn snapshot(&self) -> JobView {
        lock(&self.view).clone()
    }
}

struct MState {
    jobs: BTreeMap<JobId, Arc<Job>>,
    queue: VecDeque<JobId>,
    running: usize,
    /// 正在跑的不排隊工作（不算進同時工作數，但結束程式時一樣要等）。
    urgent_running: usize,
    next: JobId,
    shutdown: bool,
}

struct Inner {
    st: Mutex<MState>,
    cv: Condvar,
    events: EventBus,
    max_running: AtomicUsize,
    alive_workers: AtomicUsize,
}

#[derive(Clone)]
pub struct JobManager {
    inner: Arc<Inner>,
}

/// 工作執行時拿到的把手：回報進度、檢查暫停／取消、發問。
pub struct JobCtx {
    job: Arc<Job>,
    events: EventBus,
}

impl JobCtx {
    pub fn id(&self) -> JobId {
        self.job.id
    }

    fn touch(&self) {
        self.job.dirty.store(true, Ordering::Release);
    }

    fn update(&self, f: impl FnOnce(&mut JobView)) {
        {
            let mut v = lock(&self.job.view);
            f(&mut v);
            v.rev += 1;
        }
        self.touch();
    }

    fn push_now(&self) {
        let v = self.job.snapshot();
        self.job.dirty.store(false, Ordering::Release);
        self.events.emit("jobs", json!({ "jobs": [v] }));
    }

    pub fn set_scanning(&self) {
        self.update(|v| v.state = JobState::Scanning);
        self.push_now();
    }

    pub fn set_running(&self) {
        self.update(|v| v.state = JobState::Running);
        self.push_now();
    }

    pub fn set_totals(&self, files: u64, bytes: u64) {
        self.update(|v| {
            v.files_total = files;
            v.bytes_total = bytes;
        });
    }

    pub fn add_bytes(&self, n: u64) {
        self.update(|v| v.bytes_done += n);
    }

    pub fn file_done(&self) {
        self.update(|v| v.files_done += 1);
    }

    /// 換到下一個階段（例如下載完換上傳）：進度從頭算。
    pub fn reset_progress(&self) {
        self.update(|v| {
            v.bytes_done = 0;
            v.bytes_total = 0;
            v.files_done = 0;
            v.files_total = 0;
            v.speed = 0.0;
        });
        *lock(&self.job.rate) = (0, Instant::now());
    }

    pub fn set_current(&self, path: &str) {
        self.update(|v| v.current = Some(path.to_string()));
    }

    pub fn set_message(&self, msg: &str) {
        self.update(|v| v.message = Some(msg.to_string()));
    }

    /// 單一項目失敗（工作繼續處理其他項目）。
    pub fn error(&self, path: &str, message: &str) {
        self.update(|v| {
            v.error_count += 1;
            if v.errors.len() < KEEP_ERRORS {
                v.errors.push(JobError {
                    path: path.to_string(),
                    message: message.to_string(),
                });
            }
        });
    }

    pub fn is_cancelled(&self) -> bool {
        self.job.ctl.cancel.load(Ordering::Acquire)
    }

    /// 到目前為止記下的錯誤（最多 200 筆）與總數。
    pub fn errors(&self) -> (Vec<JobError>, usize) {
        let v = lock(&self.job.view);
        (v.errors.clone(), v.error_count)
    }

    /// 有人按了暫停（工作會在下一個暫停點停下）。
    pub fn is_paused(&self) -> bool {
        self.job.ctl.pause.load(Ordering::Acquire)
    }

    /// 可以帶到別的執行緒或物件裡的「取消了沒」。
    pub fn cancel_token(&self) -> CancelToken {
        CancelToken(self.job.clone())
    }

    pub fn bytes_done(&self) -> u64 {
        lock(&self.job.view).bytes_done
    }

    /// 處理每一塊之前呼叫：暫停時在這裡等，取消了回傳 `Err`。
    pub fn checkpoint(&self) -> Result<(), Cancelled> {
        let ctl = &self.job.ctl;
        if ctl.cancel.load(Ordering::Acquire) {
            return Err(Cancelled);
        }
        if !ctl.pause.load(Ordering::Acquire) {
            return Ok(());
        }
        let entered = {
            let mut v = lock(&self.job.view);
            if v.state != JobState::Paused {
                *lock(&ctl.resume_to) = v.state;
                v.state = JobState::Paused;
                v.rev += 1;
                true
            } else {
                false
            }
        };
        if entered {
            self.push_now();
        }
        let mut g = lock(&ctl.answer);
        while ctl.pause.load(Ordering::Acquire) && !ctl.cancel.load(Ordering::Acquire) {
            g = ctl.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        drop(g);
        if ctl.cancel.load(Ordering::Acquire) {
            return Err(Cancelled);
        }
        let back = *lock(&ctl.resume_to);
        self.update(|v| {
            if v.state == JobState::Paused {
                v.state = back;
            }
        });
        self.push_now();
        Ok(())
    }

    /// 停下來問你，等到你回答（或取消）為止。
    pub fn ask(&self, q: Question) -> Result<Answer, Cancelled> {
        let ctl = &self.job.ctl;
        // 先清掉舊答案，再讓外面看得到問題——反過來的話，回答得太快會被清掉，工作就永遠等下去。
        *lock(&ctl.answer) = None;
        let prev = {
            let mut v = lock(&self.job.view);
            let prev = v.state;
            v.state = JobState::Waiting;
            v.question = Some(q);
            v.rev += 1;
            prev
        };
        self.push_now();
        let mut g = lock(&ctl.answer);
        let ans = loop {
            if ctl.cancel.load(Ordering::Acquire) {
                break None;
            }
            if let Some(a) = g.take() {
                break Some(a);
            }
            g = ctl.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        };
        drop(g);
        self.update(|v| {
            v.question = None;
            v.state = prev;
        });
        self.push_now();
        match ans {
            Some(a) if a.choice != Choice::Cancel => Ok(a),
            Some(_) => {
                ctl.cancel.store(true, Ordering::Release);
                Err(Cancelled)
            }
            None => Err(Cancelled),
        }
    }
}

impl JobManager {
    pub fn new(events: EventBus, max_running: usize) -> JobManager {
        let inner = Arc::new(Inner {
            st: Mutex::new(MState {
                jobs: BTreeMap::new(),
                queue: VecDeque::new(),
                running: 0,
                urgent_running: 0,
                next: 1,
                shutdown: false,
            }),
            cv: Condvar::new(),
            events,
            max_running: AtomicUsize::new(max_running.clamp(1, MAX_WORKERS)),
            alive_workers: AtomicUsize::new(0),
        });
        for _ in 0..MAX_WORKERS {
            let inner = inner.clone();
            inner.alive_workers.fetch_add(1, Ordering::AcqRel);
            std::thread::spawn(move || worker(inner));
        }
        let ticker = Arc::downgrade(&inner);
        std::thread::spawn(move || loop {
            std::thread::sleep(TICK);
            let Some(inner) = ticker.upgrade() else {
                return;
            };
            if lock(&inner.st).shutdown {
                return;
            }
            tick(&inner);
        });
        JobManager { inner }
    }

    pub fn set_max_running(&self, n: usize) {
        self.inner
            .max_running
            .store(n.clamp(1, MAX_WORKERS), Ordering::Release);
        self.inner.cv.notify_all();
    }

    pub fn submit(&self, meta: JobMeta, task: Task) -> JobId {
        self.submit_with(meta, task, false)
    }

    /// 不排隊的工作：不受「同時工作數」限制，馬上開始（只要還有空的執行緒）。
    pub fn submit_urgent(&self, meta: JobMeta, task: Task) -> JobId {
        self.submit_with(meta, task, true)
    }

    fn submit_with(&self, meta: JobMeta, task: Task, urgent: bool) -> JobId {
        let mut st = lock(&self.inner.st);
        let id = st.next;
        st.next += 1;
        let view = JobView {
            id,
            kind: meta.kind,
            title: meta.title,
            from: meta.from,
            to: meta.to,
            items: meta.items,
            state: JobState::Queued,
            bytes_done: 0,
            bytes_total: 0,
            files_done: 0,
            files_total: 0,
            current: None,
            speed: 0.0,
            errors: Vec::new(),
            error_count: 0,
            question: None,
            created: now_secs(),
            finished: None,
            message: None,
            result: None,
            retryable: meta.retryable,
            rev: 0,
        };
        let job = Arc::new(Job {
            id,
            urgent,
            task: Mutex::new(Some(task)),
            view: Mutex::new(view.clone()),
            ctl: Ctl {
                pause: AtomicBool::new(false),
                cancel: AtomicBool::new(false),
                answer: Mutex::new(None),
                cv: Condvar::new(),
                resume_to: Mutex::new(JobState::Running),
            },
            dirty: AtomicBool::new(false),
            rate: Mutex::new((0, Instant::now())),
        });
        st.jobs.insert(id, job);
        st.queue.push_back(id);
        prune(&mut st);
        drop(st);
        self.inner.cv.notify_all();
        self.inner.events.emit("jobs", json!({ "jobs": [view] }));
        id
    }

    pub fn list(&self) -> Vec<JobView> {
        let jobs: Vec<Arc<Job>> = lock(&self.inner.st).jobs.values().cloned().collect();
        jobs.iter().map(|j| j.snapshot()).collect()
    }

    pub fn get(&self, id: JobId) -> Option<JobView> {
        let job = lock(&self.inner.st).jobs.get(&id).cloned()?;
        Some(job.snapshot())
    }

    fn job(&self, id: JobId) -> Option<Arc<Job>> {
        lock(&self.inner.st).jobs.get(&id).cloned()
    }

    fn emit_view(&self, job: &Job) {
        job.dirty.store(false, Ordering::Release);
        self.inner
            .events
            .emit("jobs", json!({ "jobs": [job.snapshot()] }));
    }

    pub fn pause(&self, id: JobId) -> bool {
        let Some(job) = self.job(id) else {
            return false;
        };
        if job.snapshot().state.finished() {
            return false;
        }
        job.ctl.pause.store(true, Ordering::Release);
        {
            let mut v = lock(&job.view);
            if v.state == JobState::Queued {
                v.state = JobState::Paused;
                v.rev += 1;
            }
        }
        self.emit_view(&job);
        true
    }

    pub fn resume(&self, id: JobId) -> bool {
        let Some(job) = self.job(id) else {
            return false;
        };
        job.ctl.pause.store(false, Ordering::Release);
        {
            let _g = lock(&job.ctl.answer);
            job.ctl.cv.notify_all();
        }
        {
            let in_queue = lock(&self.inner.st).queue.contains(&id);
            let mut v = lock(&job.view);
            if v.state == JobState::Paused && in_queue {
                v.state = JobState::Queued;
                v.rev += 1;
            }
        }
        self.inner.cv.notify_all();
        self.emit_view(&job);
        true
    }

    pub fn cancel(&self, id: JobId) -> bool {
        let Some(job) = self.job(id) else {
            return false;
        };
        if job.snapshot().state.finished() {
            return false;
        }
        job.ctl.cancel.store(true, Ordering::Release);
        let was_queued = {
            let mut st = lock(&self.inner.st);
            let before = st.queue.len();
            st.queue.retain(|q| *q != id);
            st.queue.len() != before
        };
        if was_queued {
            let mut v = lock(&job.view);
            v.state = JobState::Cancelled;
            v.finished = Some(now_secs());
            v.message = Some("已取消".into());
            v.rev += 1;
        }
        {
            let _g = lock(&job.ctl.answer);
            job.ctl.cv.notify_all();
        }
        self.emit_view(&job);
        true
    }

    pub fn answer(&self, id: JobId, a: Answer) -> bool {
        let Some(job) = self.job(id) else {
            return false;
        };
        if job.snapshot().state != JobState::Waiting {
            return false;
        }
        *lock(&job.ctl.answer) = Some(a);
        job.ctl.cv.notify_all();
        true
    }

    pub fn pause_all(&self) {
        let ids: Vec<JobId> = lock(&self.inner.st).jobs.keys().copied().collect();
        for id in ids {
            self.pause(id);
        }
    }

    pub fn resume_all(&self) {
        let ids: Vec<JobId> = lock(&self.inner.st).jobs.keys().copied().collect();
        for id in ids {
            self.resume(id);
        }
    }

    /// 拿掉已結束的工作（只是從清單上拿掉，跟檔案無關）。
    pub fn clear_finished(&self) -> usize {
        let mut st = lock(&self.inner.st);
        let before = st.jobs.len();
        st.jobs.retain(|_, j| !j.snapshot().state.finished());
        let n = before - st.jobs.len();
        drop(st);
        self.inner.events.emit("jobs_cleared", json!({}));
        n
    }

    /// 還有沒結束的工作嗎（關視窗時決定要不要縮到系統匣）。
    pub fn busy(&self) -> bool {
        self.list().iter().any(|v| !v.state.finished())
    }

    /// 結束程式前：取消所有工作，最多等 `wait` 讓它們收拾自己的暫存檔。
    pub fn shutdown(&self, wait: Duration) {
        let ids: Vec<JobId> = lock(&self.inner.st).jobs.keys().copied().collect();
        for id in ids {
            self.cancel(id);
        }
        let deadline = Instant::now() + wait;
        let active = |st: &MState| st.running + st.urgent_running;
        while active(&lock(&self.inner.st)) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        lock(&self.inner.st).shutdown = true;
        self.inner.cv.notify_all();
    }

    /// 已經結束程式（不再接新工作）。
    pub fn is_shut_down(&self) -> bool {
        lock(&self.inner.st).shutdown
    }

    /// 等到工作結束（測試用）。
    pub fn wait(&self, id: JobId, timeout: Duration) -> Option<JobView> {
        let deadline = Instant::now() + timeout;
        loop {
            let v = self.get(id)?;
            if v.state.finished() {
                return Some(v);
            }
            if Instant::now() >= deadline {
                return Some(v);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn prune(st: &mut MState) {
    let finished: Vec<JobId> = st
        .jobs
        .iter()
        .filter(|(_, j)| lock(&j.view).state.finished())
        .map(|(id, _)| *id)
        .collect();
    if finished.len() > KEEP_FINISHED {
        for id in &finished[..finished.len() - KEEP_FINISHED] {
            st.jobs.remove(id);
        }
    }
}

fn next_runnable(st: &mut MState, urgent: bool) -> Option<Arc<Job>> {
    let pos = st.queue.iter().position(|id| {
        st.jobs
            .get(id)
            .map(|j| j.urgent == urgent && !j.ctl.pause.load(Ordering::Acquire))
            .unwrap_or(!urgent)
    })?;
    let id = st.queue.remove(pos)?;
    st.jobs.get(&id).cloned()
}

fn worker(inner: Arc<Inner>) {
    loop {
        let job = {
            let mut st = lock(&inner.st);
            loop {
                if st.shutdown {
                    inner.alive_workers.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
                if let Some(j) = next_runnable(&mut st, true) {
                    st.urgent_running += 1;
                    break j;
                }
                if st.running < inner.max_running.load(Ordering::Acquire) {
                    if let Some(j) = next_runnable(&mut st, false) {
                        st.running += 1;
                        break j;
                    }
                }
                st = inner
                    .cv
                    .wait_timeout(st, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        run_one(&inner, &job);
        if job.urgent {
            lock(&inner.st).urgent_running -= 1;
        } else {
            lock(&inner.st).running -= 1;
        }
        inner.cv.notify_all();
    }
}

fn run_one(inner: &Inner, job: &Arc<Job>) {
    let ctx = JobCtx {
        job: job.clone(),
        events: inner.events.clone(),
    };
    let task = lock(&job.task).take();
    let outcome = match task {
        _ if job.ctl.cancel.load(Ordering::Acquire) => Err("已取消".to_string()),
        None => Err("內部錯誤：這個工作沒有內容".to_string()),
        Some(task) => {
            {
                let mut v = lock(&job.view);
                v.state = JobState::Running;
                v.rev += 1;
                *lock(&job.rate) = (v.bytes_done, Instant::now());
            }
            ctx.push_now();
            match catch_unwind(AssertUnwindSafe(|| task(&ctx))) {
                Ok(r) => r,
                Err(p) => {
                    let msg = p
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "未知".into());
                    Err(format!("內部錯誤：{msg}"))
                }
            }
        }
    };
    let cancelled = job.ctl.cancel.load(Ordering::Acquire);
    {
        let mut v = lock(&job.view);
        v.rev += 1;
        v.finished = Some(now_secs());
        v.speed = 0.0;
        v.question = None;
        v.current = None;
        match outcome {
            _ if cancelled => {
                v.state = JobState::Cancelled;
                v.message = Some("已取消".into());
            }
            Ok(result) => {
                v.state = JobState::Done;
                v.result = result;
                if v.error_count > 0 {
                    v.message = Some(format!("完成，{} 項沒做成", v.error_count));
                }
            }
            Err(m) => {
                v.state = JobState::Failed;
                v.message = Some(m);
            }
        }
    }
    job.dirty.store(false, Ordering::Release);
    inner
        .events
        .emit("jobs", json!({ "jobs": [job.snapshot()] }));
}

fn tick(inner: &Inner) {
    let jobs: Vec<Arc<Job>> = lock(&inner.st).jobs.values().cloned().collect();
    let mut changed = Vec::new();
    for j in jobs {
        let active = matches!(lock(&j.view).state, JobState::Running);
        if active {
            let mut r = lock(&j.rate);
            let mut v = lock(&j.view);
            let dt = r.1.elapsed().as_secs_f64();
            if dt > 0.05 {
                let inst = (v.bytes_done.saturating_sub(r.0)) as f64 / dt;
                v.speed = if v.speed == 0.0 {
                    inst
                } else {
                    0.6 * v.speed + 0.4 * inst
                };
                *r = (v.bytes_done, Instant::now());
            }
        }
        if j.dirty.swap(false, Ordering::AcqRel) || active {
            changed.push(j.snapshot());
        }
    }
    if !changed.is_empty() {
        inner.events.emit("jobs", json!({ "jobs": changed }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(t: &str) -> JobMeta {
        JobMeta {
            kind: "test".into(),
            title: t.into(),
            from: None,
            to: None,
            items: 1,
            retryable: false,
        }
    }

    #[test]
    fn jobs_run_and_report_results() {
        let m = JobManager::new(EventBus::new(), 2);
        let id = m.submit(
            meta("ok"),
            Box::new(|ctx| {
                ctx.set_totals(1, 10);
                ctx.add_bytes(10);
                ctx.file_done();
                Ok(Some(json!({"n": 1})))
            }),
        );
        let v = m.wait(id, Duration::from_secs(5)).unwrap();
        assert_eq!(v.state, JobState::Done);
        assert_eq!(v.bytes_done, 10);
        assert_eq!(v.result, Some(json!({"n": 1})));
        let bad = m.submit(meta("bad"), Box::new(|_| Err("壞了".into())));
        let v = m.wait(bad, Duration::from_secs(5)).unwrap();
        assert_eq!(v.state, JobState::Failed);
        assert_eq!(v.message.as_deref(), Some("壞了"));
        let boom = m.submit(meta("panic"), Box::new(|_| panic!("炸了")));
        let v = m.wait(boom, Duration::from_secs(5)).unwrap();
        assert_eq!(v.state, JobState::Failed);
        assert!(v.message.unwrap().contains("炸了"));
    }

    #[test]
    fn pause_resume_and_cancel_work_at_checkpoints() {
        let m = JobManager::new(EventBus::new(), 1);
        let id = m.submit(
            meta("loop"),
            Box::new(|ctx| {
                for _ in 0..10_000 {
                    if ctx.checkpoint().is_err() {
                        return Err("取消".into());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    ctx.add_bytes(1);
                }
                Ok(None)
            }),
        );
        std::thread::sleep(Duration::from_millis(30));
        assert!(m.pause(id));
        std::thread::sleep(Duration::from_millis(50));
        let a = m.get(id).unwrap();
        assert_eq!(a.state, JobState::Paused);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            m.get(id).unwrap().bytes_done,
            a.bytes_done,
            "暫停時不能有進度"
        );
        assert!(m.resume(id));
        std::thread::sleep(Duration::from_millis(50));
        assert!(m.get(id).unwrap().bytes_done > a.bytes_done);
        assert!(m.cancel(id));
        let v = m.wait(id, Duration::from_secs(5)).unwrap();
        assert_eq!(v.state, JobState::Cancelled);
    }

    #[test]
    fn queued_jobs_wait_for_a_free_slot_and_can_be_cancelled_before_starting() {
        let m = JobManager::new(EventBus::new(), 1);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let g2 = gate.clone();
        let first = m.submit(
            meta("first"),
            Box::new(move |_| {
                let (lk, cv) = &*g2;
                let mut open = lock(lk);
                while !*open {
                    open = cv.wait(open).unwrap();
                }
                Ok(None)
            }),
        );
        let second = m.submit(meta("second"), Box::new(|_| Ok(None)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(m.get(second).unwrap().state, JobState::Queued);
        assert!(m.cancel(second));
        assert_eq!(m.get(second).unwrap().state, JobState::Cancelled);
        *lock(&gate.0) = true;
        gate.1.notify_all();
        assert_eq!(
            m.wait(first, Duration::from_secs(5)).unwrap().state,
            JobState::Done
        );
        assert_eq!(m.get(second).unwrap().state, JobState::Cancelled);
    }

    #[test]
    fn questions_block_until_answered() {
        let m = JobManager::new(EventBus::new(), 1);
        let id = m.submit(
            meta("ask"),
            Box::new(|ctx| {
                let a = ctx
                    .ask(Question {
                        kind: "exists".into(),
                        path: "/x".into(),
                        name: "x".into(),
                        src: None,
                        dst: None,
                        dst_is_dir: false,
                        can_replace: true,
                    })
                    .map_err(|_| "取消".to_string())?;
                Ok(Some(serde_json::to_value(a).unwrap()))
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while m.get(id).unwrap().state != JobState::Waiting {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(m.get(id).unwrap().question.is_some());
        assert!(m.answer(
            id,
            Answer {
                choice: Choice::KeepBoth,
                apply_all: true
            }
        ));
        let v = m.wait(id, Duration::from_secs(5)).unwrap();
        assert_eq!(v.state, JobState::Done);
        assert_eq!(
            v.result,
            Some(json!({"choice": "keep_both", "apply_all": true}))
        );
    }

    #[test]
    fn cancelling_while_waiting_for_an_answer_stops_the_job() {
        let m = JobManager::new(EventBus::new(), 1);
        let id = m.submit(
            meta("ask"),
            Box::new(|ctx| {
                ctx.ask(Question {
                    kind: "exists".into(),
                    path: "/x".into(),
                    name: "x".into(),
                    src: None,
                    dst: None,
                    dst_is_dir: false,
                    can_replace: true,
                })
                .map_err(|_| "取消".to_string())?;
                Ok(None)
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while m.get(id).unwrap().state != JobState::Waiting {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(m.cancel(id));
        assert_eq!(
            m.wait(id, Duration::from_secs(5)).unwrap().state,
            JobState::Cancelled
        );
    }

    #[test]
    fn the_final_state_always_has_the_highest_revision() {
        // 進度快照與「完成」事件可能交錯送出：介面靠版本號丟掉晚到的舊快照，所以「完成」一定要是最大的版本。
        let bus = EventBus::new();
        let m = JobManager::new(bus.clone(), 1);
        let id = m.submit(
            meta("rev"),
            Box::new(|ctx| {
                for _ in 0..200 {
                    ctx.add_bytes(1);
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(None)
            }),
        );
        m.wait(id, Duration::from_secs(10));
        std::thread::sleep(TICK * 3);
        let b = bus.wait_since(0, Duration::from_millis(10));
        let mut best: Option<(u64, String)> = None;
        for e in b.events {
            for j in e.payload["jobs"].as_array().cloned().unwrap_or_default() {
                if j["id"] != id {
                    continue;
                }
                let rev = j["rev"].as_u64().unwrap();
                let st = j["state"].as_str().unwrap().to_string();
                if best.as_ref().map(|(r, _)| rev >= *r).unwrap_or(true) {
                    best = Some((rev, st));
                }
            }
        }
        assert_eq!(best.unwrap().1, "done");
    }

    #[test]
    fn progress_is_pushed_as_events() {
        let bus = EventBus::new();
        let m = JobManager::new(bus.clone(), 1);
        let id = m.submit(meta("e"), Box::new(|_| Ok(None)));
        m.wait(id, Duration::from_secs(5));
        let b = bus.wait_since(0, Duration::from_millis(10));
        assert!(b.events.iter().all(|e| e.name == "jobs"));
        let states: Vec<String> = b
            .events
            .iter()
            .flat_map(|e| e.payload["jobs"].as_array().cloned().unwrap_or_default())
            .map(|j| j["state"].as_str().unwrap().to_string())
            .collect();
        assert!(states.contains(&"queued".to_string()));
        assert!(states.contains(&"done".to_string()));
    }
}
