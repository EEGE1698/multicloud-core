//! 介面看得到的錯誤：一個代碼（給程式判斷）加一句中文說明（給人看）。

use serde::{Deserialize, Serialize};
use std::io;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn new(code: &str, message: impl Into<String>) -> ApiError {
        ApiError {
            code: code.to_string(),
            message: message.into(),
        }
    }

    pub fn bad_args(message: impl Into<String>) -> ApiError {
        ApiError::new("bad_args", message)
    }

    pub fn internal(message: impl Into<String>) -> ApiError {
        ApiError::new("internal", message)
    }

    /// 依 I/O 錯誤的種類給代碼與說明。`what`＝在做什麼（「讀不到這個資料夾」）。
    pub fn io(what: &str, path: &str, e: &io::Error) -> ApiError {
        let code = match e.kind() {
            io::ErrorKind::NotFound => "not_found",
            io::ErrorKind::PermissionDenied => "permission",
            io::ErrorKind::AlreadyExists => "exists",
            _ => "io",
        };
        ApiError::new(code, format!("{what}：{path}（{}）", io_text(e)))
    }
}

/// I/O 錯誤的白話說明（常見的幾種用中文，其餘照系統原文）。
pub fn io_text(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "找不到".into(),
        io::ErrorKind::PermissionDenied => "沒有權限，或檔案正被別的程式使用".into(),
        io::ErrorKind::AlreadyExists => "已經有同名的項目".into(),
        _ => e.to_string(),
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}
