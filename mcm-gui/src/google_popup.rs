//! Tauri WebView 版的 Google 登入彈出視窗（Windows 上用）。
//!
//! 解決的問題跟 `mcm_app::google_popup` 寫的一樣：rclone 沒有瀏覽器，Google
//! OAuth 授權打不開瀏覽器。視窗版（mcm-gui）自己有 WebView，就不用退回系統
//! 預設瀏覽器：直接在 App 裡開一個小視窗（`google-login`），用戶在裡面完成
//! Google 登入，程式看得到視窗開到哪一頁——
//!
//! * Google Drive（rclone OAuth）：視窗開 rclone 印出的 loopback 授權網址，
//!   完成與否看 rclone 跑完的結果（`Accounts::add` 裡已經接了彈出邏輯，
//!   視窗版跑到那裡時用的是這個 launcher，不是系統瀏覽器）。
//! * TeraBox（純網頁登入）：`open_terabox_login_window` 開 TeraBox 登入頁，
//!   視窗一到 `/main`（全部文件，只有登入後才到得了）就自動關閉、回報完成；
//!   用戶自己關掉視窗算取消；超過逾時算逾時。
//!
//! 注意：這個檔案在 Linux VM 上**沒有**經過 `cargo check`——mcm-gui 要 GTK3
//! 才能建置，這台 VM 沒有裝（bug 報告裡 `cargo test --workspace` 也是這樣被
//! 擋下的）。程式是對著本機 Tauri 2.12.5 的原始碼寫的（`WebviewWindowBuilder::new`、
//! `.on_navigation`、`AppHandle: Manager`、`WebviewWindow::close` 都已核對），
//! 但出貨前一定要在 Windows 上跑一次 `cargo check -p mcm-gui`。
//!
//! 安全：跟核心模組一樣，密碼與兩步驟驗證只在 WebView 視窗裡由用戶自己輸入，
//! 程式不讀、不存、不記錄；`GooglePopupResult` 裡沒有密碼、授權碼、token。

use mcm_app::google_popup::{
    is_terabox_logged_in_url, GooglePopupRequest, GooglePopupResult, PopupHandle, PopupLauncher,
    PopupOutcome,
};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindowBuilder};

/// 彈出視窗的標籤（全 App 唯一；重開前先把舊的關掉）。
pub const GOOGLE_LOGIN_WINDOW_LABEL: &str = "google-login";

/// Tauri WebView 版 launcher：把 `mcm_app::google_popup` 的要求開成 App 內視窗。
pub struct TauriPopupLauncher {
    app: AppHandle,
}

impl TauriPopupLauncher {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

pub struct TauriPopupHandle {
    window: tauri::WebviewWindow,
}

impl PopupHandle for TauriPopupHandle {
    fn close(&mut self) {
        let _ = self.window.close();
    }

    fn title(&self) -> &str {
        "Google 登入"
    }
}

impl PopupLauncher for TauriPopupLauncher {
    fn open(
        &self,
        _req: &GooglePopupRequest,
        url: &str,
    ) -> Result<Box<dyn PopupHandle>, String> {
        // 視窗標題放短的就好；完整的提醒（要用哪個帳號登入）由呼叫端的
        // 程式訊息顯示，不要塞進標題。
        let window = open_popup_window(&self.app, url, "Google 登入")?;
        Ok(Box::new(TauriPopupHandle { window }))
    }
}

/// 開一個 WebView 彈出視窗（共用邏輯：先關掉同名舊視窗、再開新的）。
/// `prompt` 只拿來當視窗標題的提示字，太長會被截掉，呼叫端傳短一點的。
pub fn open_popup_window(
    app: &AppHandle,
    url: &str,
    prompt: &str,
) -> Result<tauri::WebviewWindow, String> {
    if let Some(old) = app.get_webview_window(GOOGLE_LOGIN_WINDOW_LABEL) {
        let _ = old.close();
    }
    let parsed: Url = url
        .parse()
        .map_err(|e| format!("授權網址打不開：{e}"))?;
    WebviewWindowBuilder::new(app, GOOGLE_LOGIN_WINDOW_LABEL, WebviewUrl::External(parsed))
        .title(prompt)
        .inner_size(480.0, 720.0)
        .center()
        .build()
        .map_err(|e| format!("彈不出瀏覽器視窗：{e}"))
}

/// TeraBox 登入彈出視窗（會阻塞等結果，呼叫端要在背景執行緒跑，不要卡住 UI）。
///
/// 流程：開 TeraBox 登入頁 → 用戶在視窗裡點「Continue with Google」完成 Google
/// 登入與兩步驟驗證 → 視窗一到 `/main` 就自動關閉、回 `Completed`；
/// 用戶自己關掉視窗回 `Cancelled`；超過 `timeout` 回 `TimedOut`。
/// 登入態留在 WebView 的瀏覽器設定檔裡，不抽 cookie、不存密碼。
pub fn open_terabox_login_window(
    app: &AppHandle,
    email_hint: Option<String>,
    timeout: Duration,
) -> GooglePopupResult {
    let started = Instant::now();
    let req = GooglePopupRequest::terabox_web(email_hint);
    let (tx, rx) = mpsc::channel::<()>();
    let build = (|| -> Result<tauri::WebviewWindow, String> {
        if let Some(old) = app.get_webview_window(GOOGLE_LOGIN_WINDOW_LABEL) {
            let _ = old.close();
        }
        let parsed: Url = mcm_app::google_popup::TERABOX_START_URL
            .parse()
            .map_err(|e| format!("TeraBox 登入頁打不開：{e}"))?;
        WebviewWindowBuilder::new(
            app,
            GOOGLE_LOGIN_WINDOW_LABEL,
            WebviewUrl::External(parsed),
        )
        .title("Google 登入 — TeraBox")
        .inner_size(480.0, 720.0)
        .center()
        // 視窗一到已登入才到的頁面就通知外面：回傳 true 是「放行這次導覽」，
        // 不是「已完成」的意思，完成由下面的等待迴圈判定。
        .on_navigation(move |url| {
            if is_terabox_logged_in_url(url.as_str()) {
                let _ = tx.send(());
            }
            true
        })
        .build()
        .map_err(|e| format!("彈不出瀏覽器視窗：{e}"))
    })();

    let finish = |outcome: PopupOutcome, final_host: Option<String>| GooglePopupResult {
        outcome,
        email_used: req.email_hint.clone(),
        auth_code_seen: false,
        final_url_host: final_host,
        elapsed_secs: started.elapsed().as_secs(),
    };

    let window = match build {
        Ok(w) => w,
        Err(_) => return finish(PopupOutcome::BrowserUnavailable, None),
    };

    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(()) => {
                let _ = window.close();
                return finish(PopupOutcome::Completed, Some("www.terabox.com".to_string()));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // 視窗沒了（用戶關掉或被關掉），發送端跟著沒了。
                return finish(PopupOutcome::Cancelled, None);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if app.get_webview_window(GOOGLE_LOGIN_WINDOW_LABEL).is_none() {
                    return finish(PopupOutcome::Cancelled, None);
                }
                if started.elapsed() >= timeout {
                    let _ = window.close();
                    return finish(PopupOutcome::TimedOut, None);
                }
            }
        }
    }
}
