//! mcm 的應用層：介面背後的一切——檔案管理（列目錄、複製、搬移、回收、還原）、傳輸佇列、同步配對、設定。
//!
//! 視窗版（`mcm-gui`，Tauri）與測試用的 HTTP 橋（`mcm-devserver`）都只呼叫 [`App::call`]，
//! 所以介面看到的行為，跟這裡的測試測到的是同一套。
//!
//! 承諾跟同步引擎一樣：沒有刪除（只有搬進回收區）、不覆蓋（取代＝舊的先進回收區）、
//! 寫入先暫存再驗證、搬移跨碟時驗證過才拿掉來源。

#![forbid(unsafe_code)]

pub mod accounts;
pub mod api;
pub mod baidu;
pub mod bookmarks;
pub mod bt;
pub mod cloudstore;
pub mod downloads;
pub mod error;
pub mod events;
pub mod fsops;
pub mod httpdl;
pub mod jobs;
pub mod links;
pub mod loc;
pub mod oneway;
pub mod ops;
pub mod pairs;
pub mod places;
pub mod rclone;
pub mod remote;
pub mod schedule;
pub mod settings;
pub mod sites;
pub mod tools;
pub mod watch;
pub mod xfer;
pub mod ytdlp;

pub use api::{App, AppOptions, JobSpec};
pub use error::ApiError;
pub use loc::Loc;
