//! mcm：多雲檔案同步工具（命令列版）的函式庫。
//!
//! 核心的同步邏輯（三方比較、保險絲、二次確認、檔名檢查）在 `sync-core`，純函式、不碰 I/O；
//! 這裡是它的「手腳」：真實檔案系統後端、狀態存檔、產品版執行器、命令列。
//!
//! 安全承諾（每一條在 `sync-core` 或這裡有測試）：沒有刪除鍵——使用者的資料只會被搬進回收區；
//! 寫入一律「暫存 → 驗證 → 放到正式路徑」；讀不到不是不存在；任何時間點崩潰，重開都不丟資料。

#![forbid(unsafe_code)]

pub mod backend;
pub mod cli;
pub mod codec;
pub mod engine;
pub mod hashcache;
pub mod hashing;
pub mod ignore;
pub mod localfs;
pub mod pairsetup;
pub mod state;
