//! 故障注入：暫時性失敗、傳輸損毀、任意時刻崩潰，以及一輪進行到一半時使用者動手。
//!
//! 包住真的 [`LocalStore`]（真檔案系統），所以測的是產品程式碼本身，不是模擬。
//! 「崩潰」＝探針回報程序死了：之後一切操作都失敗；測試隨後丟掉整個執行器，
//! 從磁碟上的狀態重新開始——跟真的被殺掉再重開一樣。
#![allow(dead_code)]

use mcm::backend::Backend;
use mcm::engine::Probe;
use mcm::localfs::LocalStore;
use std::cell::{Cell, RefCell};
use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, UNIX_EPOCH};
use sync_core::model::{Fingerprint, HashKind};
use sync_core::store::{Listing, StagingId, Store, StoreError, StoreResult};
use sync_core::sync::hub::MoveProof;

/// xorshift，種子固定就能重現。
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }
    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        self.below(den) < num
    }
    pub fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }
}

pub struct Faults {
    rng: RefCell<Rng>,
    io_fail_permille: Cell<u32>,
    corrupt_permille: Cell<u32>,
    crash_in: Cell<Option<u32>>,
    crashed: Cell<bool>,
    pub steps: Cell<u64>,
    pub crashes: Cell<u64>,
    pub injected_io: Cell<u64>,
    pub injected_corrupt: Cell<u64>,
}

impl Faults {
    pub fn new(seed: u64) -> Rc<Faults> {
        Rc::new(Faults {
            rng: RefCell::new(Rng::new(seed ^ 0xFA17_5EED)),
            io_fail_permille: Cell::new(0),
            corrupt_permille: Cell::new(0),
            crash_in: Cell::new(None),
            crashed: Cell::new(false),
            steps: Cell::new(0),
            crashes: Cell::new(0),
            injected_io: Cell::new(0),
            injected_corrupt: Cell::new(0),
        })
    }
    pub fn set_io_fail_permille(&self, p: u32) {
        self.io_fail_permille.set(p);
    }
    pub fn set_corrupt_permille(&self, p: u32) {
        self.corrupt_permille.set(p);
    }
    /// 還有幾個「會改動東西的步驟」就崩潰；0＝下一步就崩。
    pub fn arm_crash_in(&self, n: u32) {
        self.crash_in.set(Some(n));
    }
    pub fn disarm(&self) {
        self.crash_in.set(None);
        self.io_fail_permille.set(0);
        self.corrupt_permille.set(0);
    }
    /// 程式重新啟動：崩潰旗標清掉，但磁碟原樣留著。
    pub fn restart(&self) {
        self.crashed.set(false);
        self.crash_in.set(None);
    }
    fn roll(&self, permille: u32) -> bool {
        permille > 0 && self.rng.borrow_mut().below(1000) < permille as u64
    }
    pub fn roll_corrupt(&self) -> bool {
        self.roll(self.corrupt_permille.get())
    }
    pub fn read_step(&self, what: &str) -> Result<(), String> {
        if self.crashed.get() {
            return Err("crashed".into());
        }
        if self.roll(self.io_fail_permille.get()) {
            self.injected_io.set(self.injected_io.get() + 1);
            return Err(format!("injected failure at {what}"));
        }
        Ok(())
    }
}

impl Probe for Faults {
    fn step(&self, what: &str) -> Result<(), String> {
        if self.crashed.get() {
            return Err("crashed".into());
        }
        self.steps.set(self.steps.get() + 1);
        if let Some(n) = self.crash_in.get() {
            if n == 0 {
                self.crashed.set(true);
                self.crashes.set(self.crashes.get() + 1);
                return Err(format!("simulated crash before {what}"));
            }
            self.crash_in.set(Some(n - 1));
        }
        if self.roll(self.io_fail_permille.get()) {
            self.injected_io.set(self.injected_io.get() + 1);
            return Err(format!("injected failure at {what}"));
        }
        Ok(())
    }
    fn crashed(&self) -> bool {
        self.crashed.get()
    }
}

/// 使用者在這一側的動作。
#[derive(Clone, Debug)]
pub enum Edit {
    Write(String, Vec<u8>),
    Delete(String),
    Touch(String),
}

/// 傳輸途中弄壞一個位元組的讀取器（網路／匯流排上的損毀，發生在來源雜湊算完之後）。
struct Corrupting<'a> {
    inner: &'a mut dyn Read,
    at: u64,
    seen: u64,
    done: bool,
}

impl Read for Corrupting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if !self.done && self.seen + n as u64 > self.at && n > 0 {
            let i = (self.at.saturating_sub(self.seen)) as usize;
            buf[i.min(n - 1)] ^= 0x5A;
            self.done = true;
        }
        self.seen += n as u64;
        Ok(n)
    }
}

pub struct FaultyBackend {
    pub inner: LocalStore,
    pub faults: Rc<Faults>,
    root: PathBuf,
    scheduled: Vec<(u32, Edit)>,
    /// 使用者動作覆蓋或刪掉的活檔案內容（「程式造成的遺失」要和「使用者自己弄掉的」分開看）。
    pub destroyed: Rc<RefCell<Vec<Vec<u8>>>>,
    /// 實際執行了的使用者動作（預約了但這一輪操作次數不夠、沒輪到的不算）。
    pub fired: Rc<RefCell<Vec<Edit>>>,
}

impl FaultyBackend {
    pub fn new(
        inner: LocalStore,
        faults: Rc<Faults>,
        destroyed: Rc<RefCell<Vec<Vec<u8>>>>,
    ) -> Self {
        let root = inner.root().to_path_buf();
        FaultyBackend {
            inner,
            faults,
            root,
            scheduled: Vec::new(),
            destroyed,
            fired: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// 預約：第 `after` 次操作之前，使用者做 `edit`。
    pub fn schedule(&mut self, after: u32, edit: Edit) {
        self.scheduled.push((after, edit));
    }

    pub fn clear_schedule(&mut self) {
        self.scheduled.clear();
    }

    fn tick(&mut self) {
        let mut due = Vec::new();
        self.scheduled.retain_mut(|(n, e)| {
            if *n == 0 {
                due.push(e.clone());
                false
            } else {
                *n -= 1;
                true
            }
        });
        for e in due {
            self.apply(&e);
        }
    }

    pub fn apply(&mut self, e: &Edit) {
        self.fired.borrow_mut().push(e.clone());
        match e {
            Edit::Write(p, bytes) => {
                let path = self.root.join(p);
                if let Ok(old) = fs::read(&path) {
                    if &old != bytes {
                        self.destroyed.borrow_mut().push(old);
                    }
                }
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(&path, bytes);
            }
            Edit::Delete(p) => {
                let path = self.root.join(p);
                if let Ok(old) = fs::read(&path) {
                    self.destroyed.borrow_mut().push(old);
                    let _ = fs::remove_file(&path);
                }
            }
            Edit::Touch(p) => {
                let path = self.root.join(p);
                if let Ok(f) = OpenOptions::new().write(true).open(&path) {
                    if let Ok(md) = f.metadata() {
                        if let Ok(m) = md.modified() {
                            let _ = f.set_modified(m + Duration::from_secs(7));
                        }
                    }
                }
            }
        }
    }

    fn rd(&self, what: &str) -> StoreResult<()> {
        self.faults.read_step(what).map_err(StoreError::Io)
    }

    fn wr(&self, what: &str) -> StoreResult<()> {
        Probe::step(&*self.faults, what).map_err(StoreError::Io)
    }
}

impl Store for FaultyBackend {
    fn list(&mut self) -> StoreResult<Listing> {
        self.tick();
        self.rd("list")?;
        self.inner.list()
    }
    fn stat(&mut self, path: &str) -> StoreResult<Option<Fingerprint>> {
        self.tick();
        self.rd("stat")?;
        self.inner.stat(path)
    }
    fn read(&mut self, path: &str) -> StoreResult<Vec<u8>> {
        self.tick();
        self.rd("read")?;
        self.inner.read(path)
    }
    fn stage(&mut self, id: &StagingId, bytes: &[u8], mtime: i64) -> StoreResult<()> {
        let mut c = Cursor::new(bytes.to_vec());
        self.stage_stream(id, &mut c, mtime).map(|_| ())
    }
    fn stat_staged(&mut self, id: &StagingId) -> StoreResult<Option<Fingerprint>> {
        self.tick();
        self.rd("stat_staged")?;
        self.inner.stat_staged(id)
    }
    fn commit(&mut self, id: &StagingId, path: &str) -> StoreResult<()> {
        self.tick();
        if let Err(e) = self.wr("commit") {
            // 斷電若剛好落在「硬連結已經建好、暫存名還沒拿掉」之間：正式路徑和暫存名同時指向同一份內容。
            // 單數序號的暫存檔模擬這種情況。
            if self.faults.crashed() && id.serial() % 2 == 1 {
                let dest = self.root.join(path);
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::hard_link(self.root.join(id.to_string()), dest);
            }
            return Err(e);
        }
        self.inner.commit(id, path)
    }
    fn discard_staged(&mut self, id: &StagingId) -> StoreResult<()> {
        self.tick();
        self.wr("discard")?;
        self.inner.discard_staged(id)
    }
    fn recycle(&mut self, path: &str, expect: Option<&Fingerprint>) -> StoreResult<()> {
        self.tick();
        self.wr("recycle")?;
        self.inner.recycle(path, expect)
    }
    fn release_verified(&mut self, proof: MoveProof) -> StoreResult<()> {
        self.inner.release_verified(proof)
    }
}

impl Backend for FaultyBackend {
    fn hash_kinds(&self) -> &[HashKind] {
        self.inner.hash_kinds()
    }
    fn open_read(&mut self, path: &str) -> StoreResult<Box<dyn Read>> {
        self.tick();
        self.rd("open_read")?;
        self.inner.open_read(path)
    }
    fn stage_stream(
        &mut self,
        id: &StagingId,
        src: &mut dyn Read,
        mtime: i64,
    ) -> StoreResult<Fingerprint> {
        self.tick();
        if let Err(e) = self.wr("stage") {
            // 崩潰若發生在寫入途中，暫存名下會留著一份寫到一半的檔案——真實磁碟斷電就是這樣。
            if self.faults.crashed() {
                let mut half = Vec::new();
                let _ = src.take(1 + (id.serial() % 7) * 3).read_to_end(&mut half);
                let _ = self.inner.stage_stream(id, &mut Cursor::new(half), mtime);
            }
            return Err(StoreError::Io(match e {
                StoreError::Io(m) => m,
                other => format!("{other:?}"),
            }));
        }
        if self.faults.roll_corrupt() {
            self.faults
                .injected_corrupt
                .set(self.faults.injected_corrupt.get() + 1);
            let at = self.faults.rng.borrow_mut().below(4);
            let mut bad = Corrupting {
                inner: src,
                at,
                seen: 0,
                done: false,
            };
            return self.inner.stage_stream(id, &mut bad, mtime);
        }
        self.inner.stage_stream(id, src, mtime)
    }
    fn scan_warnings(&self) -> Vec<String> {
        self.inner.scan_warnings()
    }
    fn staging_leftovers(&self) -> Vec<String> {
        self.inner.staging_leftovers()
    }
}

pub fn set_mtime_plus(root: &std::path::Path, rel: &str, secs: u64) {
    let p = root.join(rel);
    if let Ok(f) = OpenOptions::new().write(true).open(&p) {
        let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(secs));
    }
}
