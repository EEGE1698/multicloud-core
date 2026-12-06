//! 把 `Rate::to_rclone_rate()` 的輸出傾印成「期望的上下行 ＋ 字串」，
//! 交給 tools/rclone-check（用 rclone 原始碼裡真正的解析函式）逐筆對照。
//!
//! 每行：`<up|-> <down|-> <字串>`，`-` 代表不限。這裡印的「期望值」是正規化**之後**的值，
//! 也就是我們打算讓 rclone 實際套用的速率。

use sync_core::net::bwlimit::{mb_to_bytes, mbit_to_bytes, Rate};

fn show(v: Option<u64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "-".to_string())
}

fn main() {
    let mut vals: Vec<Option<u64>> = vec![
        None,
        Some(0),
        Some(1),
        Some(1023),
        Some(1024),
        Some(1025),
        Some(524_288),
        Some(1_048_576),
        Some(5 * 1_048_576),
        Some(12_500_000),
        Some(1_000_000_000),
        Some(1 << 40),
        Some((1 << 40) + 1),
        Some(u64::MAX),
    ];
    // 經過換算函式的值（含極小、極大、小數）。
    for mb in [0.0, 1e-9, 0.0005, 0.5, 1.0, 2.5, 1e6, 1e30] {
        vals.push(mb_to_bytes(mb).unwrap());
    }
    for mbit in [0.0, 0.001, 8.0, 100.0, 1000.0] {
        vals.push(mbit_to_bytes(mbit).unwrap());
    }
    for &u in &vals {
        for &d in &vals {
            let r = Rate::from_bytes(u, d);
            println!("{} {} {}", show(r.up()), show(r.down()), r.to_rclone_rate());
        }
    }
}
