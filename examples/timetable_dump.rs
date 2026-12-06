//! 隨機產生時段表，印出 rclone 格式的規格字串，再把一週每一分鐘的 `Timetable::rate_at`
//! 結果傾印出來，交給 tools/rclone-check/tt（用 rclone 原始碼裡真正的 `LimitAt`）逐分鐘對照。
//!
//! 輸出：
//!   SPEC <rclone 的 bwlimit 時段字串>
//!   Q <星期 一=0..日=6> <分鐘 0..1439> <up|-> <down|->

use sync_core::net::bwlimit::{DaySet, MinuteOfDay, Rate, Slot, Timetable, Weekday};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const DAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn show(v: Option<u64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "-".to_string())
}

fn main() {
    let rates = [
        Rate::UNLIMITED,
        Rate::from_bytes(Some(1_048_576), Some(524_288)),
        Rate::from_bytes(Some(1_048_576), None),
        Rate::from_bytes(None, Some(5_242_880)),
        Rate::from_bytes(Some(2048), Some(2048)),
        Rate::from_bytes(Some(12_500_000), Some(12_500_000)),
    ];
    let starts = [0u16, 1, 59, 60, 479, 480, 720, 1020, 1380, 1438, 1439];
    let mut rng = Rng(42);
    let mut made = 0;
    while made < 150 {
        let nslots = 1 + rng.below(5) as usize;
        let mut slots = Vec::new();
        let mut spec: Vec<String> = Vec::new();
        for _ in 0..nslots {
            let mut mask = rng.below(127) as u8 + 1; // 至少一天
            if rng.below(4) == 0 {
                mask = 0b0111_1111; // 每天
            }
            let days: Vec<Weekday> = (0..7u8)
                .filter(|d| mask & (1 << d) != 0)
                .map(|d| Weekday::new(d).unwrap())
                .collect();
            let start = if rng.below(2) == 0 {
                starts[rng.below(starts.len() as u64) as usize]
            } else {
                rng.below(1440) as u16
            };
            let rate = rates[rng.below(rates.len() as u64) as usize];
            slots.push(
                Slot::new(DaySet::of(&days), MinuteOfDay::new(start).unwrap(), rate).unwrap(),
            );
            for d in &days {
                spec.push(format!(
                    "{}-{:02}:{:02},{}",
                    DAY_NAMES[d.index() as usize],
                    start / 60,
                    start % 60,
                    rate.to_rclone_rate()
                ));
            }
        }
        let Ok(table) = Timetable::new(slots) else {
            continue; // 同一天同一分鐘兩段：我們拒絕，不拿去和 rclone 比
        };
        made += 1;
        println!("SPEC {}", spec.join(" "));
        for d in 0..7u8 {
            for m in 0..1440u16 {
                let r = table.rate_at(Weekday::new(d).unwrap(), MinuteOfDay::new(m).unwrap());
                println!("Q {d} {m} {} {}", show(r.up()), show(r.down()));
            }
        }
    }
    // 空表：全天不限。
    println!("SPEC ");
    for (d, m) in [(0u8, 0u16), (3, 700), (6, 1439)] {
        let r = Timetable::empty().rate_at(Weekday::new(d).unwrap(), MinuteOfDay::new(m).unwrap());
        println!("Q {d} {m} {} {}", show(r.up()), show(r.down()));
    }
}
