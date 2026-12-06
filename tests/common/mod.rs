//! 測試用的假後端、故障注入、參考執行器與兩種「世界」。
//!
//! 這些是**測試碼**，不是產品碼：產品的執行器與真實後端要等你點頭才寫。
//! 參考執行器的用途是替純邏輯（`sync_core::sync`）施壓——把它的決策真的套用到假檔案上，
//! 在隨機操作、暫時性失敗、任意時刻崩潰之下，檢查「不丟資料」與「能收斂」。
#![allow(dead_code)]

pub mod exec;
pub mod fake_store;
pub mod faults;
pub mod hub_world;
pub mod plain_world;
pub mod rng;
