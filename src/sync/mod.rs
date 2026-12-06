//! 同步引擎的純邏輯（對應規劃書 §4.1 的「同步引擎」方塊）。
//! 全部不做 I/O：輸入是掃描結果與日誌，輸出是動作與許可。

pub mod breaker;
pub mod confirm;
pub mod decision;
pub mod guard;
pub mod hub;
pub mod pair;
pub mod retention;
pub mod round;
