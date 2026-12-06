//! 故障注入：暫時性失敗、資料損毀、任意時刻崩潰。

use super::rng::Rng;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub struct Faults {
    rng: RefCell<Rng>,
    io_fail_permille: Cell<u32>,
    corrupt_permille: Cell<u32>,
    /// 還有幾個「會改動東西的步驟」就崩潰；0＝下一步就崩。
    crash_in: Cell<Option<u32>>,
    crashed: Cell<bool>,
    /// 違反契約或不變式的紀錄（測試結尾必須是空的）。
    pub violations: RefCell<Vec<String>>,
    pub injected_io: Cell<u64>,
    pub crashes: Cell<u64>,
    pub steps: Cell<u64>,
}

impl Faults {
    pub fn new(seed: u64) -> Rc<Faults> {
        Rc::new(Faults {
            rng: RefCell::new(Rng::new(seed ^ 0xFA17_5EED)),
            io_fail_permille: Cell::new(0),
            corrupt_permille: Cell::new(0),
            crash_in: Cell::new(None),
            crashed: Cell::new(false),
            violations: RefCell::new(Vec::new()),
            injected_io: Cell::new(0),
            crashes: Cell::new(0),
            steps: Cell::new(0),
        })
    }

    pub fn set_io_fail_permille(&self, p: u32) {
        self.io_fail_permille.set(p);
    }
    pub fn set_corrupt_permille(&self, p: u32) {
        self.corrupt_permille.set(p);
    }
    pub fn arm_crash_in(&self, n: u32) {
        self.crash_in.set(Some(n));
    }
    pub fn disarm(&self) {
        self.crash_in.set(None);
        self.io_fail_permille.set(0);
        self.corrupt_permille.set(0);
    }
    /// 程式重新啟動：崩潰旗標清掉，但磁碟（假後端、日誌、基準）原樣留著。
    pub fn restart(&self) {
        self.crashed.set(false);
        self.crash_in.set(None);
    }
    pub fn crashed(&self) -> bool {
        self.crashed.get()
    }

    fn roll(&self, permille: u32) -> bool {
        permille > 0 && self.rng.borrow_mut().below(1000) < permille as u64
    }

    /// 每個「會改動東西」的步驟（寫、回收、釋放、日誌、基準）開頭呼叫。
    /// 回 Err＝這一步沒做成（崩潰或暫時性失敗）。崩潰後，任何步驟與讀取都不再成功。
    pub fn step(&self, what: &str) -> Result<(), String> {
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

    /// 唯讀操作（列表、stat、讀取）：崩潰後讀不到；平時可能暫時失敗。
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

    pub fn roll_corrupt(&self) -> bool {
        self.roll(self.corrupt_permille.get())
    }

    pub fn violate(&self, msg: String) {
        self.violations.borrow_mut().push(msg);
    }
}
