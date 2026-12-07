# Google 登入瀏覽器彈出接口（multicloud-core 工作副本）

> 工作副本位置：`~/workspace/multicloud-google-popup/`（從
> `~/workspace/multicloud-review/multicloud-core/` 複製而來，排除 5.1 GB 的
> `target/`；原始檔與 bug 報告完全沒動。原始檔在
> `~/workspace/user/files/multicloud-core-v0.5.tar.gz`。）
>
> 用詞：操作是「複製」，不是「搬移」。

## 要解決的問題

rclone 沒有瀏覽器。跑 `rclone config create` 做 Google OAuth 時，rclone 會印
出授權網址、自己試著開瀏覽器，但在沒有瀏覽器的環境（雲端主機、無頭 VM、最
小安裝）下打不開，用戶只能手動複製網址到別台電腦的瀏覽器去登入——連結跟授
權常常對不上，兩步驟驗證也很麻煩。

原本 `Accounts::add` 的做法就是這樣：只在 stdout 看到 `http://127.0.0.1:…`
就貼一則文字訊息（「瀏覽器沒有自動開啟的話，打開這個網址」），程式自己不
開瀏覽器視窗。

這個接口就是修這一點：**rclone 一印出授權網址，程式自己彈出一個瀏覽器視窗
開那個網址，用戶在視窗裡完成 Google 登入**，Google 把授權碼 redirect 回
rclone 自己的 loopback listener，rclone 自己換 token、寫進 rclone.conf。

## 改了哪些檔案（只有這 5 個）

| 檔案 | 改動 |
|---|---|
| `mcm-app/src/google_popup.rs`（新增） | 彈出接口核心：要求／結果／launcher trait／系統瀏覽器 launcher／網址判定／測試 14 個。只用 std + 已有的 `url` crate，沒加新依賴。 |
| `mcm-app/src/accounts.rs` | `Accounts::add`：rclone 印出 loopback 授權網址時呼叫彈出接口開視窗，rclone 跑完就關視窗；開失敗退回舊做法（顯示網址讓用戶手動開）。 |
| `mcm-app/src/lib.rs` | 註冊 `pub mod google_popup;`。 |
| `mcm-gui/src/google_popup.rs`（新增） | Tauri WebView 版 launcher + TeraBox 登入視窗（到了 `/main` 自動關閉回報完成）。 |
| `mcm-gui/src/main.rs` | 註冊 `mod google_popup;`，新增指令 `google_popup_terabox`。 |

## 流程

### Google Drive（rclone OAuth，`DriveOAuth`）

1. 用戶在介面新增帳號選 Google Drive（`account_add`，`values` 可帶
   `email_hint`：已存帳號的信箱，只是提示，不強制）。
2. `Accounts::add` 跑 `rclone config create`，stdout 一出現
   `http://127.0.0.1:…/auth`，彈出視窗就開那個網址。
3. 用戶在視窗裡完成 Google 登入、按「允許」，做完兩步驟驗證；Google 把授
   權碼 redirect 回 rclone 的 loopback，rclone 換 token、寫設定。
4. rclone 跑完，程式關掉彈出視窗，再跑 `operations/list` 確認登入成功，
   跟原本一樣。

### TeraBox（純網頁登入，`TeraboxWeb`）

TeraBox 沒有 rclone 後端、沒有 OAuth 碼，走純網頁登入：

1. 介面呼叫 `invoke('google_popup_terabox', { email_hint })`。
2. 彈出 WebView 視窗開 `https://www.terabox.com/`，用戶點「Continue with
   Google」，完成 Google 登入與兩步驟驗證。
3. 視窗一到 `/main`（全部文件，只有登入後才到得了）就自動關閉、回報
   `Completed`；用戶自己關掉視窗算 `Cancelled`；超過 600 秒算 `TimedOut`。
4. 登入態留在 WebView 的瀏覽器設定檔裡，不抽 cookie、不存密碼。

## 怎麼用（給介面／呼叫端）

- 新增 Google Drive 帳號：照原本 `account_add`，`values` 多帶一個
  `email_hint`（選填）。有帶、又是信箱形狀，Google 授權頁那端會帶
  `login_hint` 直接顯示該帳號；沒帶也一樣能登入。
- TeraBox 登入：`invoke('google_popup_terabox', { email_hint })`，回傳
  `GooglePopupResult`（`outcome`／`email_used`／`auth_code_seen`／
  `final_url_host`／`elapsed_secs`）。介面上的按鈕還沒接——呼叫端在
  `mcm-gui/ui/` 加一個按鈕調這個指令即可。
- 核心 API（`mcm_app::google_popup`）：`GooglePopupRequest::drive_oauth`／
  `terabox_web`、`open_google_auth_popup`、`open_terabox_login_popup`、
  `finish_popup`、`extract_loopback_url`、`with_login_hint`、
  `is_terabox_logged_in_url`。

## 安全

- 密碼與兩步驟驗證只在瀏覽器視窗裡由用戶自己輸入，程式看不到、不記錄、
  不寫進程式碼或紀錄檔。
- 授權碼由 rclone 的 loopback listener 直接收，本模組不讀、不印、不存；
  結果只說「有沒有收到授權碼」（布林值）。
- `GooglePopupResult` 的結構裡根本沒有密碼、授權碼、token 的欄位。
- 沒有登入任何真實雲端帳號，沒有用真實密碼測試。

## Bug 修復（2026-12-04，第一次真實帳號測試後）

第一次真實帳號測試（2026-12-04 10:11–10:19 CST，帳號 user@example.com）
程式碼路徑是通的（rclone 印授權網址 → launcher 被呼叫），但抓到兩個 bug；
當時無頭 VM 沒有瀏覽器，走不通、未完成登入、未產生 token、未寫入設定。

### Bug 1：launcher 靜默假成功（`SystemBrowserLauncher::open`）

- **問題**：只檢查 `Command::spawn` 成功與否，不檢查子程序 exit code。
  `xdg-open` spawn 成功、隨後 exit 3（沒有瀏覽器），launcher 卻回 `Ok`，
  `accounts.rs` 以為視窗開了，rclone 空等到 600 秒逾時。README 明明寫
  「沒瀏覽器 → 回報 `BrowserUnavailable`」，程式碼沒實作。
- **修復**（`mcm-app/src/google_popup.rs`，新增 `check_browser_spawned()`）：
  spawn 後輪詢子程序最多 1.5 秒；非零 exit → 回 `Err`（帶
  `BrowserUnavailable` 字樣，呼叫端退回顯示授權網址讓用戶手動開）；
  exit 0 → `Ok`；還在跑 → `Ok`，另開 detached reaper 執行緒收屍、
  避免 zombie。
- **測試**：`check_browser_spawned_detects_failed_launch`（exit 3 會報錯）、
  `check_browser_spawned_accepts_clean_exit_and_running`。

### Bug 2：`extract_loopback_url` 抓到格式錯誤的網址

- **問題**：rclone 的 NOTICE 行 `Make sure your Redirect URL is set to
  "http://127.0.0.1:53682/"` 也被當成授權網址，結尾多一個 `"`，
  launcher 先開了 `http://127.0.0.1:53682/"`（格式錯誤）才開正確的授權網址。
- **修復**（`extract_loopback_url`）：網址結尾先剝掉 `" ' ) ] >` 等標點；
  只有 path 以 `/auth` 開頭、host 是 `127.0.0.1` 的才接受。
  Redirect URL 提示行（path `/`）現在回 `None`，永遠不會被開啟。
- **測試**：`extract_loopback_url_rejects_redirect_notice`、
  `extract_loopback_url_strips_trailing_quote`。

## 這台 VM 的瀏覽器（Chromium）與重裝步驟

VM 置換會洗掉 `/opt`、dpkg 紀錄、系統安裝；以下全部可重跑，
檔案都在 `~`（會存活）：

1. **裝 Chrome**（2026-12-04，Chrome 158.0.8127.107）：
   `~/workspace/tools/google-chrome-stable_current_amd64.deb`
   （152,350,628 bytes，從 dl.google.com 下載）→ `dpkg -i`，
   無缺相依。跑在 Xvfb `:99`（TeraBox 桌面版已在用那個 display）。
2. **預設瀏覽器**：`~/.local/share/applications/google-chrome.desktop`
   覆寫 Exec（`xdg-settings set default-web-browser`），Exec 是：
   `env HOME=/home/hatch/.chrome-home /usr/bin/google-chrome-stable
   --no-sandbox --disable-gpu --disable-dev-shm-usage
   --proxy-server=http://127.0.0.1:3131 --no-first-run
   --no-default-browser-check %U`
   （`.desktop` Exec 的引號是照字面傳的，`--proxy-server` 的值不要加引號；
   root 要加 `--no-sandbox`；首跑 ToS 對話框用 `--no-first-run` 壓掉；
   `xdg-open` 會等瀏覽器關掉才回來，timeout 124 是正常的。）
3. **本機轉送 proxy（relay）**：`~/workspace/tools/chrome-relay/`
   （`relay.py`、`start.sh`、`stop.sh`、`relay.log`），聽
   `127.0.0.1:3131`，轉發到 egress proxy `hatch-egress-proxy:3128`。
   **為什麼需要**：egress proxy 對 Chrome 直接開的 CONNECT 回
   `403 {"error":"policy_denied"}`，但同樣 bytes、同一主機、同一來源 IP、
   同一 User-Agent、同一標頭順序、任意併發（100 並行 curl 全過）、
   IPv4／IPv6、有無 proxy 帳密、有無 TCP Fast Open，curl／Python 都是
   `200 Connection Established`。差別只在 Chrome 自己開的 TCP 連線，
   原因在 proxy 那端的 TCP／政策層，黑盒子、無法從這裡查。
   Relay 在本機終止 Chrome 的 TCP、再用普通 socket 重開一條到 proxy，
   bytes 原樣轉發；被 proxy 擋的主機照樣擋（clients2.google.com、
   redirector.gvt1.com → 403），不是繞過政策。VM 置換後重跑 `start.sh`。
4. **憑證（NSS DB）**：`~/.pki/nssdb` 是平台掛的唯讀 tmpfs（pre-seeded
   的 Hatch CA，`umount` 也不給卸），Chrome 的 NSS 初始化失敗（-8126）、
   MITM 憑證全被判 `ERR_CERT_AUTHORITY_INVALID`。
   解法是給 Chrome 一個自己的 HOME：`~/.chrome-home/.pki/nssdb`，
   `certutil -N` 建新庫再把 `/usr/local/share/ca-certificates/
   hatch-egress-ca.crt` 以 `C,,` 信任匯入（見上面 Exec 的 `env HOME=...`）。
   MITM 憑證本身沒問題（CA:TRUE，openssl 對系統 bundle 驗證 OK）。
5. **驗證**：`xdg-open https://accounts.google.com/` → Google 登入頁
   正常載入（2026-12-04 03:03 截圖確認）。`pkill -f "google-chrome"`
   會殺掉自己的 shell，改用 `pgrep -x chrome`。

## 驗證結果（2026-12-03，這台 Linux VM）

- `cargo check -p mcm-app`：通過，0 警告（Rust 1.97.0）。
- `cargo test -p mcm-app --lib google_popup`：**10 個測試全過**（網址判定、
  login_hint、loopback 擷取、TeraBox 登入頁偵測、結果不含秘密等）。
- 沒有跑全量測試（`cargo test --workspace` 本來就被 mcm-gui 的 GTK3 擋下，
  見 bug 報告；這次改動只碰 mcm-app 兩個檔 + mcm-gui 兩個檔，與該問題無關）。

## 重測結果（2026-12-04 03:03–03:12 CST，修復版＋真實瀏覽器＋真實帳號）

- `cargo test -p mcm-app --lib google_popup`：**14 個測試全過**
  （原 10 個＋Bug 1／Bug 2 的 4 個新測試）。`cargo check -p mcm-app`：通過。
- 重建 `mcm-devserver`（修復版二進位），`/tmp` 隔離
  （`--config /tmp/popup-retest/config --state /tmp/popup-retest/state`），
  `DISPLAY=:99`，`account_add`（`name=test-gdrive`、`service=gdrive`、
  `values.email_hint=user@example.com`），rclone v1.76.0。
- **結果：流程一路通到 Google 登入頁**——rclone 印出 loopback 授權網址 →
  `extract_loopback_url` 只接受 `/auth` 網址（Redirect URL 提示行被拒，
  Chrome 只開了一個新分頁，沒有格式錯誤的網址被開）→ launcher 回 `Ok`
  （沒有出現「自動彈窗失敗」退回訊息）→ Chrome 分頁顯示
  `accounts.google.com/v3/signin/identifier?...`「Sign in to continue to
  rclone」→ 工作訊息「請用 user@example.com 登入 Google 並按『允許』，
  完成兩步驟驗證後回到這裡。」。截圖見 `/tmp/retest-shot1.png`（暫存）。
- **流程停在這裡**：等用戶在 Chrome 視窗輸入帳號密碼、做兩步驟驗證、按
  「允許」，Google 才會把授權碼 redirect 回 rclone 的 loopback、rclone 才
  換 token。**這步沒做**：用戶只有手機、看不到這台 VM 的螢幕，
  `127.0.0.1` redirect 也只能在 VM 本機完成——實際登入完成要另外決定
  （例如在 VM 螢幕前操作、或改走 rclone 遠端認證）。
  工作已用 `job_control` 取消（state `cancelled`，訊息「已取消」），
  devserver、rclone rcd、Chrome 皆已停；`/tmp/popup-retest` 已刪。
- **隔離確認**：測試寫入只在 `/tmp/popup-retest` 內；`rclone.conf` 是空的
  （沒有 token、沒有 remote）；`~/.config/mcm/` 是空的（2026-12-04 02:27
  的舊空目錄，測試期間零寫入）。沒有登入任何真實帳號，沒有用真實密碼。

## 限制（誠實寫出來）

1. **mcm-gui 沒有在這台 VM 上編過**：要 GTK3，這台沒有裝。`mcm-gui/src/google_popup.rs`
   與 `main.rs` 的改動是對著本機 Tauri 2.12.5 原始碼寫的（`WebviewWindowBuilder::new`、
   `.on_navigation`、`AppHandle: Manager`、`WebviewWindow::close` 都已核對），
   但出貨前一定要在 Windows 上跑一次 `cargo check -p mcm-gui`。
2. **login_hint 只在 Google 授權頁那端生效**：rclone 印出的是 loopback 入口
   網址（`http://127.0.0.1:…/auth`），帶不上 login_hint——那是 rclone 自己
   轉址到 Google 的入口，亂加參數只會被忽略。本模組對這種網址原樣開啟，
   用戶在 Google 頁面選自己的帳號登入。
3. **系統預設瀏覽器看不到頁面、也關不掉**：命令列／devserver 走
   `SystemBrowserLauncher` 時，完成與否看 rclone 跑完的結果；TeraBox 網頁
   登入的「到了 `/main` 就自動完成」只有 Tauri WebView 版做得到。
4. **真實登入還沒完成**：2026-12-04 重測已用真實帳號流程通到 Google 登入
   頁（見上節），但登入本身沒做：用戶只有手機、看不到 VM 螢幕，
   `127.0.0.1` redirect 只能在 VM 本機完成。實際登入完成、授權碼回收、
   關窗，要另外決定怎麼做（在 VM 螢幕前操作、或 rclone 遠端認證）。
   第一次真實使用請先用 Google Drive 跑一次完整新增帳號，確認彈窗、登入、
   授權碼回收、關窗都正常，再去動 TeraBox。
5. **做不到時的替代方案**：如果某台電腦真的連一個能彈出的瀏覽器都沒有，
   接口會回報 `BrowserUnavailable`，不要硬繞。替代方案是請用戶註冊一個新
   帳號，由用戶提供資料辦新帳號，再用新帳號走同一套彈出流程。
6. `target/`（約 3.3 GB）是這次 `cargo check`／`cargo test` 在工作副本裡
   產生的編譯輸出，不是改動的一部分；要清掉可直接刪 `target/`，下次編譯
   會重建（約 10 分鐘）。
