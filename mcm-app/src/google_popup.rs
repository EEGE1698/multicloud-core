//! Google 驗證的瀏覽器彈出接口。
//!
//! 要解決的問題：rclone 沒有瀏覽器。跑 `rclone config create` 做 Google OAuth
//! 時，rclone 會印出授權網址、自己試著開瀏覽器，但在沒有瀏覽器的環境（雲端
//! 主機、無頭 VM、最小安裝）下打不開，用戶只能手動複製網址到別台電腦的瀏覽器
//! 去登入——連結跟授權常常對不上，兩步驟驗證也很麻煩。
//!
//! 原本 `Accounts::add` 的做法就是上面這樣：只在 stdout 看到
//! `http://127.0.0.1:…` 就貼一則文字訊息（「瀏覽器沒有自動開啟的話，打開這個
//! 網址」），程式自己不開瀏覽器視窗。這個模組把「彈出瀏覽器、讓用戶在裡面
//! 完成 Google 登入、把結果傳回程式」做成一個接口，rclone 印出授權網址，
//! 彈出視窗就開那個網址；用戶在裡面完成 Google 登入、按「允許」，Google 把
//! 授權碼 redirect 回 rclone 自己的 loopback listener，rclone 自己換 token、
//! 寫進 rclone.conf。本模組不經手授權碼、不存 token，只負責開視窗、等 rclone
//! 跑完、關視窗。
//!
//! * `DriveOAuth`（Google Drive 走 rclone OAuth）：rclone 印出 loopback 授權網址
//!   `http://127.0.0.1:<port>/auth?...` 後，彈出視窗開那個網址；用戶在裡面用
//!   信箱登入 Google、按「允許」，Google 把授權碼 redirect 回 rclone 自己的
//!   loopback listener，rclone 自己換 token、寫進 rclone.conf。本模組不經手
//!   授權碼、不存 token，只負責開視窗、等 rclone 跑完、關視窗。
//! * `TeraboxWeb`（TeraBox 走純網頁登入，沒有 rclone 後端、沒有 OAuth 碼）：
//!   彈出視窗開 `https://www.terabox.com/`，用戶在裡面點「Continue with
//!   Google」，用信箱登入、做完兩步驟驗證，回到 TeraBox 全部文件頁就算完成。
//!   登入態留在瀏覽器本身，本模組不抽 cookie、不存密碼。
//!
//! 兩種模式：
//!
//! * `DriveOAuth`（Google Drive 走 rclone OAuth）：rclone 印出 loopback 授權網址
//!   `http://127.0.0.1:<port>/auth?...` 後，彈出視窗開那個網址；用戶在裡面
//!   完成 Google 登入、按「允許」，Google 把授權碼 redirect 回 rclone 的
//!   loopback，rclone 換 token、寫設定。完成與否看 rclone 跑完的結果。
//! * `TeraboxWeb`（TeraBox 走純網頁登入，沒有 rclone 後端、沒有 OAuth 碼）：
//!   彈出視窗開 `https://www.terabox.com/`，用戶在裡面點「Continue with
//!   Google」，完成 Google 登入與兩步驟驗證，回到 TeraBox 全部文件頁就算完成。
//!   登入態留在瀏覽器本身，本模組不抽 cookie、不存密碼。
//!
//! 信箱提示（可選，不是強制）：
//!
//! * `email_hint` 是呼叫端傳進來的已存帳號信箱（例如 Google Drive／TeraBox
//!   共用的那個 Google 帳號），只用來方便用戶認出該登哪個帳號。程式不把任何
//!   用戶信箱寫死在程式碼裡；沒有提供也不擋路，直接開授權網址讓用戶自己登入。
//! * 網址本身就是 Google 授權頁時（`accounts.google.com/o/oauth2/…`），會順手
//!   帶上 `login_hint=<信箱>`，Google 就會直接顯示該信箱的帳號選擇器
//!   （`with_login_hint`）。
//! * rclone 印出的 loopback 入口網址（`http://127.0.0.1:…/auth`）帶不上
//!   login_hint——那是 rclone 自己轉址到 Google 的入口，不是 Google 授權頁，
//!   亂加參數只會被 rclone 忽略。本模組對這種網址原樣開啟，用戶在 Google
//!   頁面選自己的帳號登入。這一點不要誇大：login_hint 的生效位置在 Google
//!   那端，不在 loopback 入口。
//! * 不限制登入方式：用戶在 Google 頁面用信箱或手機號碼登入都可以，程式不擋、
//!   不判斷，兩步驟驗證也在視窗裡由用戶自己完成。
//!
//! 做不到時的替代方案：
//!
//! * 如果這台電腦真的連一個能彈出的瀏覽器都沒有（也沒有系統預設瀏覽器可開），
//!   彈出接口會回報 `BrowserUnavailable`，不要硬繞。替代方案是請用戶註冊一個
//!   新帳號，由用戶提供資料辦新帳號，再用新帳號走同一套彈出流程。
//!
//! 安全承諾：
//!
//! * 絕不在聊天、紀錄檔、程式碼裡要密碼、寫密碼。密碼只在瀏覽器視窗裡由用戶
//!   自己輸入，程式看不到、也不記錄。
//! * 授權碼（`code`）由 rclone 的 loopback listener 直接收，本模組不讀、不印、
//!   不存；回報結果只說「有沒有收到授權碼」（布林值），不含碼本身。
//! * `GooglePopupResult` 的結構裡根本沒有放密碼、授權碼、token 的欄位，
//!   寫不進去就洩漏不出去（見測試 `result_never_contains_secrets`）。

use serde::Serialize;
use std::time::{Duration, Instant};

/// TeraBox 登入頁（純網頁登入的起點）。
pub const TERABOX_START_URL: &str = "https://www.terabox.com/";

/// 預設等多久（跟原本 `Accounts::add` 的 OAuth 逾時一致：600 秒）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// Google 驗證的種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleAuthKind {
    /// Google Drive 走 rclone OAuth（有 loopback 授權網址）。
    DriveOAuth,
    /// TeraBox 走純網頁登入（沒有 rclone 後端、沒有 OAuth 碼）。
    TeraboxWeb,
}

/// 彈出一次瀏覽器驗證的要求。
#[derive(Debug, Clone)]
pub struct GooglePopupRequest {
    pub kind: GoogleAuthKind,
    /// 已存帳號的信箱（呼叫端傳入，例如新增帳號表單的 `email_hint`），只是提示，
    /// 讓用戶認出該登哪個帳號。沒有提供也不擋路；不是信箱形狀就不拿去帶
    /// login_hint，但一樣正常開授權網址讓用戶自己登入。
    pub email_hint: Option<String>,
    /// OAuth 模式：rclone 印出的 loopback 授權網址（`http://127.0.0.1:…/auth`）。
    /// Web 模式用不到（起點固定是 TeraBox 登入頁）。
    pub auth_url: Option<String>,
    /// 驗證等多久，逾時就關視窗、回報 `TimedOut`。
    pub timeout: Duration,
}

impl GooglePopupRequest {
    /// Google Drive OAuth：rclone 印出授權網址後彈出。
    pub fn drive_oauth(email_hint: Option<String>) -> Self {
        Self {
            kind: GoogleAuthKind::DriveOAuth,
            email_hint,
            auth_url: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// TeraBox 網頁登入：彈出視窗開 TeraBox 登入頁。
    pub fn terabox_web(email_hint: Option<String>) -> Self {
        Self {
            kind: GoogleAuthKind::TeraboxWeb,
            email_hint,
            auth_url: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// 彈出前檢查：目前不擋任何提示。信箱提示只是提示——是信箱形狀才拿去帶
    /// login_hint，不是也沒關係，授權網址一樣正常開、用戶自己登入。
    pub fn validate(&self) -> Result<(), String> {
        Ok(())
    }

    /// 真正拿去帶 login_hint 的信箱：只有信箱形狀才回 `Some`，其他一律 `None`
    ///（不擋路、不報錯）。
    pub fn login_hint_email(&self) -> Option<&str> {
        self.email_hint
            .as_deref()
            .filter(|hint| is_email(hint))
    }

    /// 這次驗證要開的網址（OAuth：帶 login_hint 的授權網址；Web：TeraBox 登入頁）。
    pub fn target_url(&self) -> Result<String, String> {
        match self.kind {
            GoogleAuthKind::DriveOAuth => {
                let url = self
                    .auth_url
                    .as_ref()
                    .ok_or_else(|| "還沒有 rclone 的授權網址，無法彈出瀏覽器".to_string())?;
                Ok(match self.login_hint_email() {
                    Some(email) => with_login_hint(url, email),
                    None => url.clone(),
                })
            }
            GoogleAuthKind::TeraboxWeb => Ok(TERABOX_START_URL.to_string()),
        }
    }

    /// 顯示給用戶的提醒（彈出視窗標題／程式訊息共用同一句）。
    pub fn user_prompt(&self) -> String {
        match self.login_hint_email() {
            Some(email) => format!(
                "請用 {email} 登入 Google 並按「允許」，完成兩步驟驗證後回到這裡。"
            ),
            None => "請在瀏覽器完成 Google 登入並按「允許」，完成兩步驟驗證後回到這裡。"
                .to_string(),
        }
    }
}

/// 彈出驗證的結果。注意：這個結構裡沒有密碼、授權碼、token 的欄位。
/// `Serialize` 是為了讓 Tauri 指令直接把結果回給介面。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GooglePopupResult {
    pub outcome: PopupOutcome,
    /// 這次提醒用戶用的信箱（只是提示用的信箱，不是密碼）。
    pub email_used: Option<String>,
    /// rclone 的 loopback 有沒有收到授權碼（只有「有／沒有」，不含碼本身）。
    pub auth_code_seen: bool,
    /// 結束時視窗最後的網址主機（例如 `www.terabox.com`；拿不到就 `None`）。
    pub final_url_host: Option<String>,
    /// 從彈出到結束花了幾秒。
    pub elapsed_secs: u64,
}

/// 彈出驗證的結局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PopupOutcome {
    /// 用戶在視窗裡完成驗證（OAuth：rclone 收到授權碼且後續檢查通過；
    /// Web：視窗到了已登入才到的頁面）。
    Completed,
    /// 用戶自己關掉視窗／按取消。
    Cancelled,
    /// 超過 `timeout` 還沒完成。
    TimedOut,
    /// 這台電腦開不了瀏覽器視窗（也沒有可用的系統瀏覽器）。
    BrowserUnavailable,
    /// 其他失敗（訊息裡不含密碼或授權碼）。
    Failed,
}

impl GooglePopupResult {
    /// 寫進紀錄檔／回報用的摘要：只有結局、信箱提示、有沒有授權碼、花了幾秒，
    /// 保證不含任何秘密（結構裡本來就沒有秘密可寫）。
    pub fn summary_redacted(&self) -> String {
        format!(
            "Google 彈出驗證：{:?}（信箱提示：{}，授權碼：{}，最後頁面：{}，耗時 {} 秒）",
            self.outcome,
            self.email_used.as_deref().unwrap_or("未指定"),
            if self.auth_code_seen { "已收到" } else { "未收到" },
            self.final_url_host.as_deref().unwrap_or("未知"),
            self.elapsed_secs,
        )
    }
}

/// 瀏覽器彈出視窗的把手：開的人負責在驗證結束後關掉它。
pub trait PopupHandle {
    /// 關掉彈出視窗（系統瀏覽器關不掉就什麼都不做，見 `SystemBrowserHandle`）。
    fn close(&mut self);
    /// 視窗標題（寫進提示用）。
    fn title(&self) -> &str;
}

/// 能彈出瀏覽器視窗的東西：系統預設瀏覽器、或 Tauri WebView。
/// 實作只負責「開視窗、給把手」，驗證流程（等 rclone、看網址）由呼叫端決定，
/// 這樣同一套邏輯在視窗版（Tauri WebView）與命令列（系統瀏覽器）都能用。
pub trait PopupLauncher {
    fn open(&self, req: &GooglePopupRequest, url: &str) -> Result<Box<dyn PopupHandle>, String>;
}

/// 系統預設瀏覽器（`xdg-open`／`open`／`cmd /C start`）：到處都能用，
/// 但程式關不掉它、也看不到它開到哪一頁；完成與否由呼叫端判斷
/// （OAuth：rclone 跑完；Web：用戶按「我登入好了」或視窗被關掉）。
pub struct SystemBrowserLauncher;

pub struct SystemBrowserHandle {
    title: String,
}

impl PopupHandle for SystemBrowserHandle {
    fn close(&mut self) {
        // 系統瀏覽器是用戶的程式，mcm 不能替用戶關掉它；
        // 用戶自己關視窗，或驗證完成後由 rclone 結束來認定。
    }

    fn title(&self) -> &str {
        &self.title
    }
}

impl PopupLauncher for SystemBrowserLauncher {
    fn open(&self, req: &GooglePopupRequest, url: &str) -> Result<Box<dyn PopupHandle>, String> {
        let (program, args) = browser_open_command(url);
        let mut cmd = std::process::Command::new(&program);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // 用戶的瀏覽器要留著跑，mcm 不等它結束。
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => return Err(format!("打不開系統瀏覽器（{program}）：{e}")),
        };
        check_browser_spawned(child, &program, req)
    }
}

/// spawn 之後確認瀏覽器真的起來了。
///
/// spawn 成功只代表把開瀏覽器的程序叫起來了，不代表瀏覽器真的開了：
/// xdg-open 在沒有瀏覽器的機器上 spawn 成功、隨即以非零狀態退出（exit 3），
/// 舊寫法直接回 Ok，呼叫端就以為視窗已開、rclone 空等到 600 秒逾時。
/// 這裡等一小段時間（最多 1.5 秒）：
///
/// * 子程序已經以非零狀態退出 → 瀏覽器開失敗，回 `Err`（BrowserUnavailable），
///   讓呼叫端退回手動開網址（見 README 承諾）。
/// * 子程序已經以 0 退出 → 啟動器已把網址交給瀏覽器，算成功。
/// * 子程序還在跑 → 瀏覽器（或轉交程序）已經啟動，算成功；另開執行緒收屍，
///   避免留下僵屍行程。
fn check_browser_spawned(
    mut child: std::process::Child,
    program: &str,
    req: &GooglePopupRequest,
) -> Result<Box<dyn PopupHandle>, String> {
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(Box::new(SystemBrowserHandle {
                        title: req.user_prompt(),
                    }));
                }
                return Err(format!(
                    "打不開系統瀏覽器（{program} 以狀態 {status} 退出，BrowserUnavailable）：這台電腦可能沒有安裝瀏覽器"
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Ok(Box::new(SystemBrowserHandle {
                        title: req.user_prompt(),
                    }));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                return Err(format!("打不開系統瀏覽器（{program}）：{e}"));
            }
        }
    }
}

/// 測試／無視窗環境用的 launcher：只記下要開的網址，不真的開瀏覽器。
#[cfg(test)]
pub struct NullLauncher {
    pub opened: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
}

/// 各平台開系統預設瀏覽器的指令（純函式，方便測試；真的開啟由 launcher 做）。
/// 回傳 `(程式, 參數)`。
pub fn browser_open_command(url: &str) -> (String, Vec<String>) {
    if cfg!(target_os = "windows") {
        (
            "cmd".to_string(),
            vec![
                "/C".to_string(),
                "start".to_string(),
                String::new(),
                url.to_string(),
            ],
        )
    } else if cfg!(target_os = "macos") {
        ("open".to_string(), vec![url.to_string()])
    } else {
        // Linux / 其他 Unix：xdg-open（Windows 上跑的 mcm 走 tauri 的 WebView，
        // 不走這條；但 mcm-devserver 在 Linux 上測試時會用到）。
        ("xdg-open".to_string(), vec![url.to_string()])
    }
}

/// 從 rclone 的一行輸出裡找出 loopback 授權網址（原本寫在 `accounts.rs` 內聯的
/// 邏輯，抽出來才能測試）。找不到回 `None`。
///
/// 只認 rclone 的 OAuth 入口（`/auth`）：rclone 還會印一行提示
/// `Make sure your Redirect URL is set to "http://127.0.0.1:53682/"`，
/// 那是設定用的 Redirect URL（路徑 `/`），不是授權入口，拿去開瀏覽器是錯的；
/// 而且那行把網址包在引號裡，舊寫法取到空白為止會把結尾的 `"` 也包進去，
/// 開出 `http://127.0.0.1:53682/"` 這種格式錯誤的網址。行尾黏上的引號、
/// 括號等標點一律去掉。
pub fn extract_loopback_url(line: &str) -> Option<String> {
    let i = line.find("http://127.0.0.1:")?;
    let raw: String = line[i..].chars().take_while(|c| !c.is_whitespace()).collect();
    let url = raw.trim_end_matches(|c| matches!(c, '"' | '\'' | ')' | ']' | '>'));
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str() != Some("127.0.0.1") || !parsed.path().starts_with("/auth") {
        return None;
    }
    Some(url.to_string())
}

/// 是不是 Google 的 OAuth 授權網址（才值得帶 login_hint）。
pub fn is_google_auth_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("");
    host == "accounts.google.com"
        || host.ends_with(".accounts.google.com")
        || host == "oauth2.googleapis.com"
        || u.path().contains("/o/oauth2")
}

/// 給 Google OAuth 授權網址帶上 `login_hint=<信箱>`：Google 會直接顯示該信箱
/// 的帳號選擇器，不會先問手機號碼。不是 Google 授權網址、或信箱不合法，
/// 就原樣回傳（不亂改網址）。
pub fn with_login_hint(auth_url: &str, email: &str) -> String {
    if !is_email(email) || !is_google_auth_url(auth_url) {
        return auth_url.to_string();
    }
    let Ok(mut u) = url::Url::parse(auth_url) else {
        return auth_url.to_string();
    };
    // loopback 網址本身（rclone 的 127.0.0.1）不是 Google 授權網址：
    // login_hint 要加在 Google 那一端。rclone 印出的通常就是 127.0.0.1，
    // 帶上去沒有用也不會壞事，但為了不誤導，127.0.0.1 原樣回傳，
    // 真正的 Google 授權頁由 rclone 轉址後才出現，屆時用戶在頁面選信箱。
    if u.host_str() == Some("127.0.0.1") {
        return auth_url.to_string();
    }
    let mut pairs: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.retain(|(k, _)| k != "login_hint");
    pairs.push(("login_hint".to_string(), email.to_string()));
    let query = pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                url::form_urlencoded::byte_serialize(k.as_bytes()).collect::<String>(),
                url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    u.set_query(Some(&query));
    u.to_string()
}

/// TeraBox 是不是已經登入了：只有登入後才到得了 `/main`（全部文件）或
/// `/migrate-main`（雲盤導入）頁。登入頁本身（`/`）不算。
pub fn is_terabox_logged_in_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("");
    if host != "www.terabox.com" && host != "terabox.com" {
        return false;
    }
    u.path() == "/main"
        || u.path().starts_with("/main/")
        || u.path() == "/migrate-main"
        || u.path().starts_with("/migrate-main/")
}

/// 是不是長得像信箱：有 `@`、 `@` 後面有 `.`、沒有空白。
/// 這裡只做形狀檢查，不寄驗證信。
pub fn is_email(s: &str) -> bool {
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((_, domain)) = s.split_once('@') else {
        return false;
    };
    !domain.is_empty() && domain.contains('.') && !s.starts_with('@')
}

/// 開一次 Google 驗證彈出視窗：先檢查要求、算出要開的網址、再請 launcher 開。
/// 回傳把手，呼叫端在驗證結束（rclone 跑完／用戶說好了／逾時）後負責 `close()`。
pub fn open_google_auth_popup(
    req: &GooglePopupRequest,
    launcher: &dyn PopupLauncher,
    auth_url: Option<&str>,
) -> Result<Box<dyn PopupHandle>, String> {
    req.validate()?;
    let mut req = req.clone();
    if let Some(url) = auth_url {
        req.auth_url = Some(url.to_string());
    }
    let url = req.target_url()?;
    launcher.open(&req, &url)
}

/// TeraBox 網頁登入：彈出視窗開 TeraBox 登入頁，等用戶在裡面用信箱登入 Google。
/// 回傳把手；呼叫端等用戶說好了（或 Tauri 端偵測到 `/main`）再關掉。
/// 注意：TeraBox 沒有 OAuth 碼，完成與否不能由程式自動判定（系統瀏覽器看不到
/// 網址變化）；Tauri WebView 版可用 `is_terabox_logged_in_url` 監看網址。
pub fn open_terabox_login_popup(
    email_hint: Option<String>,
    launcher: &dyn PopupLauncher,
) -> Result<Box<dyn PopupHandle>, String> {
    let req = GooglePopupRequest::terabox_web(email_hint);
    open_google_auth_popup(&req, launcher, None)
}

/// 驗證結束時收尾：關視窗、組結果。`rclone_ok` 是 rclone 跑完且後續檢查通過；
/// `auth_code_seen` 只說有沒有收到授權碼（由 rclone 的 loopback 收到與否決定）。
pub fn finish_popup(
    mut handle: Box<dyn PopupHandle>,
    outcome: PopupOutcome,
    req: &GooglePopupRequest,
    auth_code_seen: bool,
    final_url_host: Option<String>,
    started: Instant,
) -> GooglePopupResult {
    handle.close();
    GooglePopupResult {
        outcome,
        email_used: req.email_hint.clone(),
        auth_code_seen,
        final_url_host,
        elapsed_secs: started.elapsed().as_secs(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn launcher() -> NullLauncher {
        NullLauncher {
            opened: Rc::new(RefCell::new(Vec::new())),
        }
    }

    impl PopupLauncher for NullLauncher {
        fn open(&self, _req: &GooglePopupRequest, url: &str) -> Result<Box<dyn PopupHandle>, String> {
            self.opened.borrow_mut().push(url.to_string());
            Ok(Box::new(SystemBrowserHandle {
                title: "測試視窗".to_string(),
            }))
        }
    }

    #[test]
    fn email_hint_is_only_a_hint_never_a_gate() {
        // 信箱提示只是提示：是信箱形狀才拿去帶 login_hint。
        let req = GooglePopupRequest::drive_oauth(Some("user@example.com".to_string()));
        assert_eq!(req.login_hint_email(), Some("user@example.com"));
        assert!(req.validate().is_ok());
        // 不是信箱形狀（例如電話號碼）也不擋路：只是不拿去帶 login_hint，
        // 授權網址一樣正常開，用戶在 Google 頁面自己登入。
        for hint in ["0912345678", "not-an-email", "a@b"] {
            let req = GooglePopupRequest::drive_oauth(Some(hint.to_string()));
            assert_eq!(req.login_hint_email(), None, "提示 {hint} 不該拿去帶 login_hint");
            assert!(req.validate().is_ok(), "提示 {hint} 不該擋住彈出");
        }
        // 沒給提示也一樣能彈出。
        let req = GooglePopupRequest::drive_oauth(None);
        assert_eq!(req.login_hint_email(), None);
        assert!(req.validate().is_ok());
    }

    #[test]
    fn is_email_shape() {
        assert!(is_email("name@example.com"));
        assert!(!is_email("name@example"));
        assert!(!is_email("name @example.com"));
        assert!(!is_email("0912345678"));
    }

    #[test]
    fn login_hint_only_on_google_auth_urls() {
        let google = "https://accounts.google.com/o/oauth2/v2/auth?client_id=x&response_type=code&scope=drive";
        let hinted = with_login_hint(google, "user@example.com");
        assert!(hinted.contains("login_hint=user%40example.com"), "{hinted}");
        assert!(hinted.contains("client_id=x"), "原本的參數不能掉：{hinted}");
        // 已經有 login_hint 就換成新的，不重複。
        let again = with_login_hint(&hinted, "other@example.com");
        assert_eq!(again.matches("login_hint=").count(), 1);
        // rclone 的 loopback 網址原樣回傳（login_hint 是 Google 那端的事）。
        let loopback = "http://127.0.0.1:53682/auth?state=abc";
        assert_eq!(with_login_hint(loopback, "user@example.com"), loopback);
        // 不是 Google 網址不改。
        let other = "https://www.terabox.com/";
        assert_eq!(with_login_hint(other, "user@example.com"), other);
        // 信箱不合法不改。
        assert_eq!(with_login_hint(google, "0912345678"), google);
    }

    #[test]
    fn extract_loopback_url_from_rclone_output() {
        let line = "Go to the following link: http://127.0.0.1:53682/auth?state=xyz";
        assert_eq!(
            extract_loopback_url(line).as_deref(),
            Some("http://127.0.0.1:53682/auth?state=xyz")
        );
        assert_eq!(extract_loopback_url("登入中…"), None);
        assert_eq!(extract_loopback_url(""), None);
    }

    #[test]
    fn extract_loopback_url_rejects_redirect_notice() {
        // 2026-12-04 第一次真實帳號測試抓到的 bug：rclone 的 Redirect URL 提示行
        // 不是授權入口（路徑 `/`），不能拿去開瀏覽器。
        let line =
            "NOTICE: Make sure your Redirect URL is set to \"http://127.0.0.1:53682/\"";
        assert_eq!(extract_loopback_url(line), None);
        // 就算沒有引號，路徑 `/` 的 Redirect URL 一樣不認。
        let line2 = "Redirect URL is http://127.0.0.1:53682/ (set it in the console)";
        assert_eq!(extract_loopback_url(line2), None);
    }

    #[test]
    fn extract_loopback_url_strips_trailing_quote() {
        // 授權網址被引號包住時，結尾的引號不能算網址的一部分。
        let line = "Go to: \"http://127.0.0.1:53682/auth?state=xyz\"";
        assert_eq!(
            extract_loopback_url(line).as_deref(),
            Some("http://127.0.0.1:53682/auth?state=xyz")
        );
        let line2 = "link: (http://127.0.0.1:53682/auth?state=xyz)";
        assert_eq!(
            extract_loopback_url(line2).as_deref(),
            Some("http://127.0.0.1:53682/auth?state=xyz")
        );
    }

    #[test]
    #[cfg(target_family = "unix")]
    fn check_browser_spawned_detects_failed_launch() {
        // 2026-12-04 第一次真實帳號測試抓到的 bug：xdg-open 在沒瀏覽器的機器上
        // spawn 成功、隨即 exit 3，舊寫法直接回 Ok。現在要回 Err（BrowserUnavailable）。
        let req = GooglePopupRequest::drive_oauth(None);
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 3")
            .spawn()
            .unwrap();
        let err = match check_browser_spawned(child, "xdg-open", &req) {
            Ok(_) => panic!("exit 3 的啟動器應該回 Err（BrowserUnavailable）"),
            Err(e) => e,
        };
        assert!(err.contains("BrowserUnavailable"), "{err}");
        assert!(err.contains("3"), "{err}");
    }

    #[test]
    #[cfg(target_family = "unix")]
    fn check_browser_spawned_accepts_clean_exit_and_running() {
        let req = GooglePopupRequest::drive_oauth(None);
        // 立刻以 0 退出：啟動器已把網址交給瀏覽器，算成功。
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        assert!(check_browser_spawned(child, "xdg-open", &req).is_ok());
        // 還在跑（瀏覽器已啟動）：等到 1.5 秒期限就回 Ok。
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 5")
            .spawn()
            .unwrap();
        assert!(check_browser_spawned(child, "xdg-open", &req).is_ok());
    }

    #[test]
    fn terabox_logged_in_detection() {
        assert!(is_terabox_logged_in_url("https://www.terabox.com/main?category=all"));
        assert!(is_terabox_logged_in_url("https://www.terabox.com/migrate-main/chinese"));
        assert!(!is_terabox_logged_in_url("https://www.terabox.com/"));
        assert!(!is_terabox_logged_in_url("https://www.terabox.com/login"));
        assert!(!is_terabox_logged_in_url("https://accounts.google.com/signin"));
        assert!(!is_terabox_logged_in_url("not a url"));
    }

    #[test]
    fn user_prompt_names_the_email_hint() {
        // 有信箱提示就寫進提醒，讓用戶認出該登哪個帳號；不限制登入方式。
        let req = GooglePopupRequest::terabox_web(Some("user@example.com".to_string()));
        assert!(req.validate().is_ok());
        assert!(req.user_prompt().contains("user@example.com"));
        assert!(!req.user_prompt().contains("不要用手機號碼"));
        // 沒給提示也有通用提醒，一樣能彈出。
        let req = GooglePopupRequest::terabox_web(None);
        assert!(req.user_prompt().contains("完成 Google 登入"));
    }

    #[test]
    fn target_url_for_each_kind() {
        let mut drive = GooglePopupRequest::drive_oauth(Some("user@example.com".to_string()));
        assert!(drive.target_url().is_err(), "還沒有授權網址就不能彈出");
        drive.auth_url = Some("http://127.0.0.1:53682/auth?state=abc".to_string());
        assert_eq!(
            drive.target_url().unwrap(),
            "http://127.0.0.1:53682/auth?state=abc"
        );
        let web = GooglePopupRequest::terabox_web(Some("user@example.com".to_string()));
        assert_eq!(web.target_url().unwrap(), TERABOX_START_URL);
    }

    #[test]
    fn open_popup_goes_through_launcher_with_email_prompt() {
        let l = launcher();
        let req = GooglePopupRequest::terabox_web(Some("user@example.com".to_string()));
        let started = Instant::now();
        let handle = open_google_auth_popup(&req, &l, None).unwrap();
        assert_eq!(l.opened.borrow().as_slice(), [TERABOX_START_URL]);
        let result = finish_popup(
            handle,
            PopupOutcome::Completed,
            &req,
            false,
            Some("www.terabox.com".to_string()),
            started,
        );
        assert_eq!(result.outcome, PopupOutcome::Completed);
        assert_eq!(result.email_used.as_deref(), Some("user@example.com"));
        assert!(!result.auth_code_seen);
    }

    #[test]
    fn result_never_contains_secrets() {
        // 就算流程裡真的出現過授權碼，結果裡也只能有布林值，印出來不能有碼。
        let result = GooglePopupResult {
            outcome: PopupOutcome::Completed,
            email_used: Some("user@example.com".to_string()),
            auth_code_seen: true,
            final_url_host: Some("www.terabox.com".to_string()),
            elapsed_secs: 42,
        };
        let summary = result.summary_redacted();
        assert!(!summary.contains("4/0A"), "摘要不能含授權碼");
        assert!(!summary.contains("ya29."), "摘要不能含 token");
        assert!(summary.contains("已收到"));
    }

    #[test]
    fn browser_open_command_is_sane() {
        let (prog, args) = browser_open_command("https://www.terabox.com/");
        assert!(!prog.is_empty());
        assert!(args.iter().any(|a| a.contains("terabox.com")));
    }
}
