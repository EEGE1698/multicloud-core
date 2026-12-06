//! 事件匯流排：核心 → 介面的單向通知（工作進度、同步狀態…）。
//!
//! 視窗版把每個事件直接推給 WebView；測試用的 HTTP 橋用「長輪詢」拿序號之後的事件。

use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const KEEP: usize = 4000;

pub type Sink = Arc<dyn Fn(&str, &Value) + Send + Sync>;

#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub seq: u64,
    pub name: String,
    pub payload: Value,
}

#[derive(Default)]
struct BusState {
    seq: u64,
    buf: VecDeque<Event>,
    sinks: Vec<Sink>,
}

#[derive(Clone, Default)]
pub struct EventBus {
    inner: Arc<(Mutex<BusState>, Condvar)>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 長輪詢的結果。`gap`＝要的序號太舊、中間有事件已經被擠掉，介面應該整個重新整理。
#[derive(Debug, Serialize)]
pub struct Batch {
    pub latest: u64,
    pub events: Vec<Event>,
    pub gap: bool,
}

impl EventBus {
    pub fn new() -> EventBus {
        EventBus::default()
    }

    pub fn emit(&self, name: &str, payload: Value) {
        let sinks = {
            let (m, cv) = &*self.inner;
            let mut st = lock(m);
            st.seq += 1;
            let ev = Event {
                seq: st.seq,
                name: name.to_string(),
                payload: payload.clone(),
            };
            st.buf.push_back(ev);
            while st.buf.len() > KEEP {
                st.buf.pop_front();
            }
            cv.notify_all();
            st.sinks.clone()
        };
        // 在鎖外呼叫，免得接收端回頭呼叫匯流排時卡死。
        for s in sinks {
            s(name, &payload);
        }
    }

    pub fn add_sink(&self, f: impl Fn(&str, &Value) + Send + Sync + 'static) {
        lock(&self.inner.0).sinks.push(Arc::new(f));
    }

    pub fn latest(&self) -> u64 {
        lock(&self.inner.0).seq
    }

    /// 序號大於 `after` 的事件；目前沒有就最多等 `timeout`。
    pub fn wait_since(&self, after: u64, timeout: Duration) -> Batch {
        let (m, cv) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut st = lock(m);
        while st.seq <= after {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            st = cv
                .wait_timeout(st, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let oldest = st.buf.front().map(|e| e.seq).unwrap_or(st.seq + 1);
        let gap = after + 1 < oldest && st.seq > after;
        Batch {
            latest: st.seq,
            events: st.buf.iter().filter(|e| e.seq > after).cloned().collect(),
            gap,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn events_get_increasing_numbers_and_reach_sinks() {
        let bus = EventBus::new();
        let seen = Arc::new(AtomicUsize::new(0));
        let s2 = seen.clone();
        bus.add_sink(move |_, _| {
            s2.fetch_add(1, Ordering::SeqCst);
        });
        bus.emit("a", json!(1));
        bus.emit("b", json!(2));
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        let b = bus.wait_since(0, Duration::from_millis(1));
        assert_eq!(b.latest, 2);
        assert_eq!(b.events.len(), 2);
        assert!(!b.gap);
        assert_eq!(
            bus.wait_since(1, Duration::from_millis(1)).events[0].name,
            "b"
        );
    }

    #[test]
    fn long_poll_wakes_up_when_something_happens() {
        let bus = EventBus::new();
        let b2 = bus.clone();
        let t = std::thread::spawn(move || b2.wait_since(0, Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(50));
        bus.emit("x", json!(null));
        let got = t.join().unwrap();
        assert_eq!(got.events.len(), 1);
    }

    #[test]
    fn a_too_old_cursor_is_reported_as_a_gap() {
        let bus = EventBus::new();
        for i in 0..(KEEP + 10) {
            bus.emit("e", json!(i));
        }
        let b = bus.wait_since(1, Duration::from_millis(1));
        assert!(b.gap);
        assert_eq!(b.events.len(), KEEP);
    }
}
