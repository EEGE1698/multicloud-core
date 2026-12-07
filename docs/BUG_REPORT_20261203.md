# multicloud-core v0.5 — Bug 報告（分級）

**日期：** 2026-12-03
**底本：** `~/workspace/user/files/multicloud-core-v0.5.tar.gz`（v0.5），規劃書 `~/workspace/user/files/upload.md` v0.15（2026-10-25，1,061 行），`README.md`
**工作目錄：** `~/workspace/multicloud-review/`（原始碼在 `multicloud-core/`，四組分工報告在 `work/`，測試日誌在 `work/logs/`）
**方法：** 靜態審查為主 ＋ 實跑測試。**沒有修改任何原始碼，沒有登入任何真實雲端帳號，沒有上傳任何檔案。** 這台電腦是 Linux（Ubuntu 24.04），產品目標是 Windows 10/11，所以 Windows-only 路徑是讀程式碼、沒有執行。
**範圍（使用者收窄）：** 只寫程式碼和優化＋使用者角度的回饋，不寫商業模式、收費、行銷。維持高水準：人性化、更多功能不能放低準確度與穩定性。
**用詞：** 以下中文一律用「複製」不用「搬移」（使用者 2026-12-03 21:34 明確糾正：操作是複製，不是搬移）。程式碼裡的識別字（`JobSpec::Move`、`sync/move`、`movefile`）照原文引用，那正是要修的 bug 所在。

## 摘要

| 項目 | 結果 |
|---|---|
| 實跑測試（3 個可建置 crate） | **549 通過，0 失敗，0 忽略**（sync-core 293、mcm 114、mcm-app 142，23 分 56 秒）。`cargo test --workspace` 本身跑不起來（見下）。 |
| `cargo test --workspace`（文件寫的指令） | **被擋下，0 個測試執行。** `mcm-gui`（Tauri）建置要 GTK3（`gdk-3.0.pc`，`libgtk-3-dev` 未安裝），exit 101。 |
| Clippy `-- -D warnings` | **FAIL，1 個錯誤：** `mcm-app/src/baidu.rs:76`（`clippy::unnecessary_lazy_evaluations`）。sync-core＋mcm 乾淨。 |
| 隨機世界 30 倍 | **11/11 通過**，測試時間 312 秒（文件寫「約 1 分鐘」，這台 VM 只有 1.5 個共享 CPU）。 |
| 變異測試 224 / 223 抓到 | **未重跑驗證**（要 35–50 分鐘，且基準指令被 GTK 問題擋住）。靜態確認 `mutants.py` 有 224 個 id 含對照 `X5`。 |
| rclone-check | 計數驗證通過（729 條速率字串、151 個 SPEC、1,512,003 次查詢）。零不符的 Go 對照**未重跑**（這台沒裝 Go）。 |
| UI smoke test | **跑不起來**（缺 Playwright、缺 Chromium、`mcm-devserver` 未建置）。 |
| 原始發現（四組） | 83 條；去重後 **79 條獨立問題：P0 7 條、P1 35 條、P2 37 條**（另有 1 條測試層 P0，見 §0.5）。去重說明：拖放預設搬移在傳輸組與 UI 組各報一次，算 1 條；鏡像回收在同步組與傳輸組各報一次，算 1 條；樞紐移出在三組各報一次，算 1 條。 |
| 最嚴重結論 | **現在不能說「可以穩定運行」。** 7 個 P0 裡 6 個跟「沒說刪就動了來源檔案」有關，1 個是帳號憑證明文備份。測試本身全綠，但測試證明的二次確認在出貨的雲端路徑上是關掉的（見 Top 5 第 1 條），所以「測試全過」不等於「穩定」。 |

**嚴重度定義：** P0＝會丟資料／錯誤同步／當機／憑證外洩，或違反約法三章；P1＝錯誤結論／不穩定／傳輸失敗（資料通常還在回收區或來源，但使用者會看到檔案消失、同步卡住或白傳）；P2＝體驗／效能／潛在問題。

---

## §0 約法三章核對（專節，使用者立下的驗收標準）

### §0.1 現在有效的規則（以最新一次使用者指示為準）

1. **預設複製：** 使用者沒說刪除之前，所有轉移都是複製，來源不動、不複製覆蓋、不刪除。
2. **刪除＝進回收：** 就算之後要刪，也要先移進回收桶／垃圾桶、可還原、永久保留，絕不是永久刪除。
3. **鐵律例外（2026-12-03 21:31，使用者明確，只有這一條凌駕上面兩條）：** 已經確認傳到 TeraBox 的檔案，**可以**從 PikPak 清掉。範圍極窄：只限已確認傳到 TeraBox 一次的影片檔、只限 PikPak、只在記錄之後、確認方式是「檔案在 TeraBox 看得到、名稱與大小都對得上」。沒有確認就不能清，其他檔案一律仍是複製-only。
4. **隱私（2026-12-03）：** 不要掃描／打開／播放／讀取使用者雲端檔案的內容。只列使用者指定資料夾裡的檔名／路徑與大小（複製所需），用大小／時間驗證。影片標題多半是誇張吸流量的標題，不要當真、不要用標題評斷檔案。
5. **登入使用（2026-12-03 21:24）：** 已儲存的 Google 登入（及其他已存雲端登入），每次使用前都要先問使用者，不能自動使用。
6. **用詞：** 操作是「複製」，不是「搬移」。

> 注意：上面第 3 條是後來才立的鐵律例外。四組審查員工作時只知道第 1–2 條，所以他們把「任何移除來源」都列為 P0。本報告維持這個判定，但補充：**唯一合法的來源移除，是第 3 條那種「已驗證傳到 TeraBox ＋ 已記錄 ＋ 只清 PikPak 影片檔」的清掉動作**。其他任何移除來源（拖放預設、鏡像回收、搬移後永久刪除來源、測試裡的自動移出）都不符合第 3 條，仍是 P0。

### §0.2 核對總表

| # | 檢查 | 結論 |
|---|---|---|
| 1 | 預設轉移是複製；只有使用者明確選了才做其他操作 | **FAIL — P0。** 同碟／同帳號拖放預設是搬移（見 §2 第 2 條）；檔案管理員的搬移用永久刪除拿掉來源（見 P0-6） |
| 2 | 不覆蓋同名檔案（每個 copy/move 都有 `--ignore-existing`） | **PASS。** 5 個 rclone 呼叫點全部驗證有 `no_overwrite()`，另有 `done==0` 事後檢查。唯一缺口見 P1：目錄搬移 `sync/move` 的撞名處理（§3.3） |
| 3 | 取代時舊版先進回收，**且**新檔驗證成功後才取代 | **FAIL（順序錯誤）— P0。** 雲端路徑先回收舊版、再傳新檔（見 §2 第 3 條）。同步引擎與本機路徑的順序是對的，只有雲端傳輸路徑反了 |
| 4 | 回收＝自設回收資料夾、永久保留、可還原；沒有自動清理 | **PASS（機制本身）。** 本機與雲端回收區都不自動清理，撞名加後綴，有還原路徑。破例見 P0-6（搬移來源不進回收）與 P1（雲端回收搬後不驗證） |
| 5 | 沒有預設的 move / sync / delete / purge / cleanup | **FAIL — P0。** 預設拖放搬移、鏡像回收、刪除傳播，三者都是預設行為。rclone 白名單本身是 PASS（沒有 delete/purge/cleanup/sync 動詞，有測試鎖住） |
| 6 | PikPak / MEGA / 百度特殊路徑不繞過規則 | **大致 PASS，2 項疑似。** PikPak 分享正確拒絕自動轉存；百度轉存／離線不刪來源。疑似：PikPak `decompress` 沒傳覆寫控制；百度 `transfer` 靠 `cd` 跨程序殘留（見 §3.2 T-05） |
| 7 | 樞紐移出（保留期滿移出本機） | **目前 PASS（因為根本沒接線）。** `begin_move_out` 沒有生產呼叫者，兩個 `release_verified` 實作都拒絕。**接線後就是 P0**，見 §3.1 S/C-06：必須先有持久化日誌＋明確 opt-in＋回收優先，不能自動跑 |
| 8 | 測試本身有沒有違反規則 | **FAIL（測試層 P0，見 §0.5）。** 樞紐移出測試斷言「保留期滿自動永久移除本機副本」，沒有逐檔指示。另有明確 `"op": "move"` 的測試，需按 21:34 糾正改成複製 |

### §0.3 通過的項目（值得保留）

- rclone 白名單沒有 delete/purge/cleanup/sync，有測試 `nothing_that_deletes_is_allowed` 鎖住；`backend/command` 只允許 `addurl` / `decompress` / `features`，`delete-src-file` 明確拒絕。
- 每個 rclone copy/move 都帶 `--ignore-existing`，傳完還檢查真的有傳（`done==0` 就報錯，不當成功）。
- 傳輸安全鏈（本機與同步引擎）：暫存檔 → fsync → 驗證 → 回收舊版 → 不覆蓋提交；基準最後寫。
- 回收機制本身：本機 `.mc-recycle/<時間>/…`、雲端 `.mc-recycle/<時間>/…`，撞名加後綴，永久保留，可還原。
- 移出證明本身的設計：不可複製、一次有效、發出前兩朵雲雜湊必須全等、發出前先寫日誌（文件測試鎖住不可複製）。
- PikPak 分享拒絕自動轉存（rclone 不支援，程式誠實拒絕而不是硬做）。

### §0.4 隱私規則對修法的影響

同步驗證本質上要讀檔案內容算雜湊（本機複製驗證、同步比對），`RcloneStore::open_read` 會把雲端檔案整份下載到 `%TEMP%` 再讀。這與使用者的隱私規則（不讀雲端檔案內容、只用大小／時間驗證）衝突，修法時要這樣處理，不要反過來放寬隱私規則：

- 雲端已有列表雜湊時優先用列表雜湊，不要下載算雜湊。
- 內容雜湊驗證改成**明確 opt-in**，介面上要說清楚「同步驗證會讀取檔案內容算雜湊」。
- 衝突對話框、待處理問題不要為了「給更多依據」而去讀檔案內容或顯示標題判斷；只給大小／時間＋「看不出來就說看不出來」。

### §0.5 測試層的 P0（需要使用者裁決，不是出貨程式碼的 bug）

- **樞紐移出測試**（`tests/hub_protocol.rs:67,103,115,123,251,398,500,527,548,876` 等＋ `tests/sync_random.rs` 的 hub 測試）：斷言保留期滿自動永久移除本機副本，只有保留期設定、沒有逐檔指示。出貨程式碼目前拒絕移出，所以這是「測試在幫一個違反規則的行為背書」，接線那天就會變成真 P0。**修法：** 測試要改成斷言「沒有明確 opt-in 就不移出；有 opt-in 也要先進回收」。
- **明確 `"op": "move"` 的測試**（`mcm-app/tests/app.rs:232,275,297,309`、`cloud.rs:403,435`、GUI `ui_smoke.py` 的拖放搬移）：來源在驗證複製後被移除。按使用者 21:34 糾正（操作是複製不是搬移），這些測試的預設語義要改成複製；「搬移」只能是使用者明確選了搬移之後的動作，且來源移除要走回收，不是永久刪除。

---

## §1 測試實跑結果（2026-12-03，Linux，cargo 1.97.0，rclone v1.76.0）

| 檢查 | 結果 |
|---|---|
| `cargo test -p sync-core -p mcm -p mcm-app` | **549 通過，0 失敗，0 忽略**，23 分 56 秒。sync-core 293（含 guards 31、hub_protocol 29、laws 16、laws_guard 10、sync_random 11、doctests 2）、mcm 114、mcm-app 142。17 個 rclone 雲端測試真的跑了（alias／memory remote，沒有真實帳號）。 |
| `cargo test --workspace`（文件寫的指令） | **被擋下。** `mcm-gui` 的 `gdk-sys` 要 GTK3（`libgtk-3-dev` 未安裝），exit 101，0 個測試執行。`mcm-gui` 本身 0 個 Rust 測試，但它是 workspace 成員，建置失敗就拖垮整串。 |
| Clippy `-D warnings` | **FAIL，1 個錯誤。** `mcm-app/src/baidu.rs:76`（`clippy::unnecessary_lazy_evaluations`，`.then(\|\| …)` 應改 `.then_some(…)`）。sync-core＋mcm 乾淨。 |
| 隨機世界 30 倍 | **11/11 通過**，312 秒。文件寫「約 1 分鐘」是硬體相關數字，這台 VM 只有 1.5 個共享 CPU。 |
| yt-dlp 測試 | **靜默空跑。** `mcm-app/tests/ytdlp.rs:83` 在 `MCM_TEST_YTDLP` 未設時 0.00 秒直接回傳，算在 549 通過裡，但什麼都沒測。 |
| UI smoke test | **跑不起來。** 缺 Playwright、缺 Chromium、`mcm-devserver` 未建置。 |
| upload.md §2.8 宣稱核對 | 隨機世界通過，但數字過時（現在預設約 10,000 個世界，不是 5,200；30 倍約 300,000 個，不是 156,000）；崩潰掃描通過（含最小崩潰點數斷言）；變異測試 224/223 **未重跑**（要 35–50 分鐘，且基準指令被 GTK 擋住）；rclone-check 計數驗證通過，零不符的 Go 對照**未重跑**（沒裝 Go）；laws 16、laws_guard 10、guards 31 全部通過。 |
| 文件數字漂移 | README「約 513 個」測試 vs 實際 549；upload.md `mcm`「113 個」vs 實際 114。只影響文件，不影響程式。 |

**測試結論：** 測試本身全綠，但不能直接讀成「穩定」。最關鍵的反例是 §2 第 1 條：測試證明有效的二次確認，在出貨的雲端同步路徑上根本沒開。

---

## §2 最該先修的 Top 5（全部是穩定運行相關）

### 1. P0 — 出貨的雲端雙向同步把二次確認整個關掉了
- **位置：** `mcm-app/src/pairs.rs:915`（`run_cloud_twoway`）＋ `mcm/src/engine.rs:201-208`（`local_guard`）
- **證據：** `local_guard` 把確認設成 `ConfirmPolicy::IMMEDIATE`（1 次、0 秒間隔、0 秒寬限），註解說「本機列表是準的，不需要二次確認」。但雲端那條路也用同一個 guard。`GuardConfig::standard`（2 次、10 分鐘、1 小時寬限，`guard.rs:36-44`）在生產程式碼裡**零呼叫者**。
- **使用者會感受到：** 剛傳到 Google Drive 的檔案，下一輪列表還沒出現（rclone 文件說共用雲端硬碟＋`--fast-list` 延遲約 1 小時），同步立刻判定「雲端刪了」，把本機那份搬進回收區；樞紐還會連鎖把另一朵雲的副本也回收。檔案找得回來，但使用者看到的是「檔案憑空從三個地方消失」。
- **修法：** `run_cloud_twoway` 改用 `GuardConfig::standard`（雲端側），本機—本機才用 `local_guard`。**要一起修** §3.1 S-01（確認帳本只在記憶體，重開機連 1 小時寬限一起丟掉），否則修完這條會先撞上那條。**測試：** 走 `pairs.rs` 的 session 建立路徑跑 `guards.rs` 的「剛上傳的檔案在列表延遲時不被當成刪除」情境，斷言第一輪零動作。

### 2. P0 — 拖放預設是搬移，來源不經確認就消失
- **位置：** `mcm-gui/ui/pane.js:26-35`（`dragOp`）、`:668`、`:692-700`；`mcm-app/src/settings.rs:73`（`drag_mode` 預設 `"explorer"`）
- **證據：** 沒按修飾鍵、同碟／同帳號拖放回傳 `'move'`，`app.transfer` 就啟動 `JobSpec::Move`。規劃書 §4.6 明寫「兩窗格互拖＝複製，按住 Shift＝搬移」，程式碼做的是檔案總管語義，不是文件語義。側欄拖放（`app.js:224`）反而照文件做（Shift＝搬移，其餘複製）——同一個 App 兩種預設。
- **使用者會感受到：** 在同一個 Google Drive 裡拖檔案到另一個資料夾想多一份副本，結果原檔不見了；如果搬移中途失敗或取消，檔案可能兩邊都不在，只剩一個沒人提的 `.mcm-partial-*` 暫存檔。
- **修法：** 預設 `drag_mode` 改 `"copy"`，`dragOp` 沒按修飾鍵一律回 `'copy'`（Shift＝搬移、Ctrl＝複製保留）；已安裝的舊設定 `"explorer"` 要遷移到 `"copy"`，或改成預設關閉的明確選項。**測試：** `dragOp` 同 volume、無修飾鍵、mode `"explorer"` → `'copy'`；GUI 測試同帳號拖放、無按鍵 → `startJob` 收到 `op: 'copy'`。

### 3. P0 — 雲端取代時，先回收舊版、再傳新檔
- **位置：** `mcm-app/src/xfer.rs:496-513`（`one_file`）
- **證據：** 取代區塊先執行（目的地舊版 → `.mc-recycle/`），之後才跑傳輸分支。傳輸失敗（斷網、取消、rclone 錯誤）時目的地是空的：舊版在回收區，新版沒到。同步引擎（`mcm/src/engine.rs:501-560`）與本機路徑的順序是對的（驗證 → 回收 → 提交），只有雲端傳輸路徑反了。
- **使用者會感受到：** 選「取代」傳一個 2 GB 檔案，傳到 90% 失敗，檔案直接從目的資料夾消失，要自己去回收區找、自己還原。
- **修法：** 照同步引擎的兩段式順序重排：先傳到雲端暫存名（`.mc-staging-*`，`cloudstore.rs` 已有）或本機 `.mcm-partial-*` 暫存檔 → 驗證（大小＋雲端有提供的雜湊）→ 回收舊版 → 不覆蓋提交。重用 `RcloneStore::upload_staged`／`commit`，不要另寫一套。**測試：** 強制 rclone 步驟失敗的取代傳輸，斷言目的地舊版原封不動、回收區是空的。

### 4. P0 — 移除帳號時，把含有效 OAuth token 的設定明文備份
- **位置：** `mcm-app/src/accounts.rs:407-430` ＋ `mcm-app/src/rclone.rs:section_text`
- **證據：** `remove` 把整段原始 `rclone.conf`（含 `token = {"access_token":…}`）附加到只增不減的 `removed-accounts.conf`，**未加密、永久保留**。
- **使用者會感受到：** 他以為「移除帳號＝登入資料清掉了」，其實有效 token 明文躺在磁碟上，任何能讀那台電腦的人都能拿去用那朵雲。
- **修法：** 移除帳號時不要備份含 token 的原始區段；要備份也只能備份已加密的帳號設定（或只備份帳號名稱＋種類，不備份憑證），並且先撤銷／失效該 token。**測試：** 移除一個含 token 的帳號後，斷言磁碟上任何檔案都不含該 `access_token` 字串。

### 5. P0 — 鏡像模式預設回收目的地多出來的檔案，不用確認
- **位置：** `mcm-app/src/oneway.rs:78-87`（`Mirror` 的 `only_b: RecycleB`）、`:240-296`（`plan`）、`:355-390`（`breaker`）
- **證據：** 單向同步是獨立於 `sync-core` 的另一套規劃器，完全沒有 `AbsenceLedger`／二次確認。鏡像語義就是「目的地跟來源一模一樣」，來源列表沒有的檔案全部排成 `RecycleB`。唯一保護是保險絲（來源整個是空的，或一次回收超過一半且 ≥10 個檔）。9 個多出來的檔案、或殘缺列表只少了 40%，第一輪就直接回收。
- **使用者會感受到：** 選了「鏡像」同步一次，目的地裡自己放的、來源沒有的 9 個檔案全部被搬進回收區。
- **修法：** 鏡像第一次對某路徑下回收結論時，至少要求「下一次完整掃描仍不在」或列出待回收清單請使用者確認；`breaker` 的基數門檻與二次確認共用同一套 `Guard`，不要各寫一套。**測試：** 來源列表殘缺 40% 的鏡像同步，斷言零回收。

**同批要一起修的其他 P0（不在 Top 5 排名內，但同等嚴重）：**
- **P0 — 刪除傳播不用逐項確認；本機側消失完全不設防**（`src/sync/decision.rs:104-160`、`src/sync/guard.rs:138-150`）。本機側消失第一輪就動手，樞紐還會經 `MarkDeleted` 傳到另一朵雲。修法：本機側消失也要「連續兩次完整掃描都看不見」才傳遞；排除規則變更時，因規則而消失的路徑改列問題、不當刪除。
- **P0 — 檔案管理員的搬移用永久刪除拿掉來源**（`mcm-app/src/ops.rs:461`、`mcm-app/src/xfer.rs:538`、`xfer.rs:416`）。雲端→本機搬移時，先刪雲端來源、本地暫存檔還沒改成正式名稱，中途當機唯一的一份只剩 `%TEMP%` 的 `.mcm-partial-*`。修法：搬移的來源移除一律走回收（本機 `fsops::recycle`、雲端 `remote::recycle`），或至少做到「改名到正式路徑成功且再驗一次之後，才刪來源」；雲端→本機搬移改成先 `copyfile`＋驗證＋改名，最後才處理來源。


---

## §3 完整清單（去重後：P0 7、P1 35、P2 37）

> ID 保留四組的原始編號，方便對照 `work/` 裡的詳細報告。每條的完整證據、重現步驟、修法與測試都在對應的 `work/*.md`；這裡只列摘要與使用者感受。重複項只列一次，括號註明其他組的對應編號。

### §3.1 P0（7 條）

| ID | 位置 | 問題 | 使用者會感受到 |
|---|---|---|---|
| SYNC C-01 | `mcm-app/src/pairs.rs:915`、`mcm/src/engine.rs:201-208` | 雲端雙向同步用 `local_guard`／`IMMEDIATE`，二次確認關掉了；`GuardConfig::standard` 零生產呼叫者 | 剛傳上去的檔案下一輪就被當成刪了，本機那份進回收，樞紐還連鎖到另一朵雲 |
| UI U-C1 ／ TR C-01 | `mcm-gui/ui/pane.js:26-35`、`mcm-app/src/settings.rs:73` | 拖放預設是搬移（同碟／同帳號、無修飾鍵） | 想多一份副本，結果原檔不見了 |
| TR C-03 | `mcm-app/src/xfer.rs:496-513` | 雲端取代先回收舊版、再傳新檔；傳失敗目的地是空的 | 選「取代」傳大檔失敗，檔案從目的資料夾消失，要自己去回收區找 |
| TR T-09a | `mcm-app/src/accounts.rs:407-430` | 移除帳號把含有效 OAuth token 的 `rclone.conf` 明文備份到 `removed-accounts.conf`，永久保留 | 以為移除帳號就清掉了，其實 token 明文躺在磁碟上 |
| SYNC C-04 ／ TR C-05b | `mcm-app/src/oneway.rs:78-87,240-296,355-390` | 鏡像模式預設回收目的地多出來的檔案，無二次確認；只有保險絲擋大批 | 選一次鏡像，目的地自己放的 9 個檔案全進回收區 |
| SYNC C-02 | `src/sync/decision.rs:104-160`、`src/sync/guard.rs:138-150` | 刪除傳播不用逐項確認；本機側消失完全不設防，第一輪就動手 | 改一下排除規則、防毒隔離一個檔案，雲端對應檔案就被回收 |
| SYNC C-03 | `mcm-app/src/ops.rs:461`、`mcm-app/src/xfer.rs:538,416` | 檔案管理員搬移用永久刪除拿掉來源，不進回收；雲端→本機搬移先刪雲端來源、本地暫存檔還沒改名 | 搬移後本機沒出現、雲端也不見了，只剩藏在暫存資料夾的半成品 |

### §3.2 P1（35 條）

| ID | 位置 | 問題 | 使用者會感受到 |
|---|---|---|---|
| SYNC S-01 | `mcm/src/engine.rs:230`、`src/sync/guard.rs:61-72` | 確認帳本只在記憶體；重開機連 1 小時寫入寬限一起丟掉（`Guard::restore` 零生產呼叫者） | 傳完檔案重開一次程式，本機檔案被搬進回收區 |
| SYNC S-02 | `mcm/src/engine.rs:563,388-389`、`src/sync/guard.rs:138-150`、`src/sync/round.rs:224` | 寬限期、二次確認、檔名檢查都只認固定的一側；雲端放 A 側時全錯位（上傳沒寬限、雲端消失不設防、檔名不檢查） | 雲端當 A 側的同步組，保護全錯邊 |
| SYNC S-03 | `src/sync/confirm.rs:26-40`、`src/store.rs` | 成功但殘缺的列表無法識別；10 分鐘確認窗短於文件自己引用的約 1 小時列表延遲 | 列表少了一部分，程式當成刪了一部分 |
| SYNC S-04 | `src/sync/decision.rs`、`mcm/src/pairsetup.rs` | 排除規則變更會把檔案讀成「刪了」，立即回收另一側 | 改個排除規則，對面檔案進回收 |
| SYNC S-05 | `src/model.rs:95-117`、`mcm-app/src/cloudstore.rs:118-126` | 無雜湊／無 mtime 的雲（MEGA 經 rclone，mtime 強制為 0）：同大小改動完全看不見，會被誤配成相同 | 改了內容的檔案被當成沒改，同步漏掉 |
| SYNC S-15 | `mcm-app/src/oneway.rs:268-296,689-724` | 鏡像回收目錄時不檢查版本（`expect=None`）：計畫後新增的檔案一起被掃進回收區 | 同步進行中剛放進去的檔案也被回收 |
| SYNC C-05 | `mcm-app/src/cloudstore.rs:269-283` | 雲端回收只有事前檢查，搬的那一刻沒有判斷、事後沒有驗證（本機版有，雲端版沒有） | 同步進行中剛改好的雲端檔案被回收，改動看起來像不見了 |
| SYNC C-06 | `mcm/src/engine.rs:131-134,308`、`mcm/src/localfs.rs:532-536`、`mcm-app/src/cloudstore.rs:285-287` | 樞紐移出在生產環境沒接線、無持久化日誌；一旦照測試接上 `MemJournal`，重開機會把已移出讀成「使用者刪了」 | 目前安全是因為沒接線；接線那天就是 P0（見 §0.2 第 7 項） |
| SYNC C-07 | `src/sync/hub.rs:225-232,443-470` | 「兩朵雲和回收區都找不到」的告警沒有強制通道（只是 enum 欄位，沒有錯誤／日誌／持久化） | 內容已經哪裡都找不回來了，程式靜悄悄地記成「已移出」 |
| TR T-01 | `mcm-app/src/remote.rs:292,316` | 同步／雲端上傳與目錄搬移不能中途取消（`rc_long` 的取消回呼寫死 `& \|\| false`，`job/stop` 到不了） | 按了取消，UI 說取消了，rclone 工作還在跑；搬移的話，來源還會在你以為停了之後被刪掉 |
| TR T-02 | `mcm-app/src/xfer.rs:567-606` | 取消撞上剛完成的搬移，留下無人提及的孤兒 `.mcm-partial-*`，來源已被刪 | 取消搬移的最後一秒，檔案兩邊都不見了，也沒人告訴你它在暫存檔裡 |
| TR T-03 | `mcm-app/src/api.rs:551-562`、`mcm-app/src/settings.rs:68` | 完全沒有 429/503 退讓（AIMD）；沒有 Google Drive 750 GiB/天計數；沒有 `--drive-stop-on-upload-limit` | 傳到一半被雲端限流，只能一直失敗重試；大量傳輸可能被限速數小時 |
| TR T-04 | `mcm-app/src/cloudstore.rs:upload_staged`、`mcm-app/src/downloads.rs:place_remote` | 無雜湊的雲靜默降級成只驗大小（MEGA 沒雜湊；PikPak MD5 有時為空），不告訴使用者 | 內容改了但大小一樣，程式說「驗證通過」 |
| TR T-05（疑似） | `mcm-app/src/baidu.rs:transfer` | 百度轉存靠 `cd` 跨三個獨立的 BaiduPCS-Go 程序殘留；成功靠子字串「成功」＋脆弱的 `ls` 解析判斷 | 百度分享轉存可能落在錯誤資料夾，同名檔案可能被覆寫 |
| TR T-06 | `mcm-app/src/oneway.rs`（缺失） | 單向同步有保險絲、沒有 Guard 二次確認（對照 `mcm/src/engine.rs:389,563`） | 雲端消失在單向同步裡第一輪就動手 |
| TR T-07 | `mcm-app/src/api/dl.rs:dl_add`、`mcm-app/src/ytdlp.rs` | 無界展開：1000 行輸入 × 每個播放清單 200 項，沒有總量上限 | 貼一個頻道書籤，展開成上千項下載任務 |
| TR T-12 | `mcm-app/src/downloads.rs:run_task` | PikPak／百度離線任務一次 `addurl` 就標 Done，檔案清單是空的，雲端下載可能還要幾小時或失敗了也看不見 | 以為下載完了，檔案根本還沒到 |
| TR T-09b | `mcm-app/src/downloads.rs`（`DlTask`） | 擺渡密碼／分享提取碼明文存在 `downloads.json` | 密碼躺在設定檔裡 |
| TR T-09c | `mcm-app/src/baidu.rs:183-184` | 百度 BDUSS／STOKEN 放在命令列上（程序列表看得到） | 憑證出現在程序列表 |
| TR T-09d | `mcm-app/src/rclone.rs`（缺失） | `rclone.conf` 從不加密（沒有 `--password-command`／設定加密，與 §4.5 不符）；rclone `obscure` 是可逆的 | 偷到設定檔就等於拿到所有雲 |
| TEST BUG-1 | `mcm-app/src/baidu.rs:76` | Clippy 錯誤：`clippy::unnecessary_lazy_evaluations`（`.then(\|\| …)` 應改 `.then_some(…)`） | `cargo clippy -- -D warnings` 失敗；一 token 修掉 |
| TEST BUG-2 | `mcm-gui/Cargo.toml`（Tauri 2）→ `gdk-sys` | `cargo test --workspace` 在這台環境跑不起來（缺 GTK3 `libgtk-3-dev`），0 個測試執行 | 文件寫的「全部測試」指令在乾淨環境跑不起來 |
| TEST BUG-4 | `mcm-app/tests/ytdlp.rs:83-87` | yt-dlp 測試在 `MCM_TEST_YTDLP` 未設時 0.00 秒空跑，算在 549 通過裡但什麼都沒測 | 549 通過不能讀成「yt-dlp 已驗證」 |
| UI U-01 | `mcm-gui/ui/app.js:224` | 側欄拖放規則跟窗格拖放不一樣（Shift＝搬移、其餘一律複製），且完全沒有游標旁提示 | 同一個 App，兩個地方拖放結果不一樣 |
| UI U-02 | `mcm-gui/ui/dialogs.js:165-166`、`mcm-app/src/jobs.rs:344-380` | 衝突對話框按 Esc（或取消）＝取消整個工作，不是略過這個檔案 | 500 個檔案的工作，因為關掉一個對話框就全取消了 |
| UI U-03 | `mcm-app/src/jobs.rs:303-340`、`mcm-app/src/xfer.rs:403-470`、`mcm-gui/ui/transfers.js:165-175` | 「暫停」沒有「暫停中」狀態；在傳的大檔會先傳完，UI 卻繼續顯示「進行中」 | 按了暫停，看起來沒反應，以為暫停失靈 |
| UI U-04 | `mcm-app/src/pairs.rs:808-821`、`mcm-gui/ui/sync.js:58-63` | 預覽會覆寫「上次結果」；狀態徽章顯示「完成／兩邊一致」，好像真的同步過，其實什麼都沒做 | 預覽完以為同步完了，其實沒動 |
| UI U-05 | `mcm-app/src/api.rs:442-476,550`、`mcm-app/src/watch.rs` | 即時同步 race：同步進行中發生的變更可能永遠不觸發下一輪（dirty 旗標被吃掉＋跑完後 3 秒靜默） | 改了檔案，同步再也不跑 |
| UI U-06 | `mcm-app/src/cloudstore.rs`（`open_read`）、`mcm-app/src/oneway.rs`、`mcm-app/src/xfer.rs` | 全程沒有磁碟空間預檢；雲端當來源時整個檔先下載到 `%TEMP%` 才開始讀 | 大檔把碟塞爆才報錯 |
| UI U-07 | `src/net/bwlimit.rs:242-303`、`mcm-app/src/settings.rs:138-177` | 限速「時段表」是死程式碼：`Timetable` 有、也對照過 rclone，但設定裡沒有、介面沒有、從不被求值 | 文件和 README 承諾的時段限速根本沒在跑 |
| UI U-08 | `mcm-app/src/fsops.rs:109-177`、`mcm-app/src/remote.rs:121-134` | 列目錄／同步掃描整包載入記憶體、沒有分頁；大資料夾（10k+ 檔）與第一次大樹同步會卡／吃記憶體 | 大資料夾一開就卡住 |
| UI U-09 | `mcm-app/src/error.rs`、`mcm/src/cli.rs:251-288`、`mcm-gui/src/main.rs` | 英文介面下後端錯誤、同步問題原因、分組標籤全部仍是中文；系統匣選單永遠是中文 | 切英文沒用，報錯還是中文 |
| UI U-10 | `mcm-gui/tauri.conf.json`（`dragDropEnabled: false`） | 「拖到檔案總管才開始下載」（§2.1 M1 要求）完全沒做；反向（從總管拖進來）也沒做 | 規劃書寫的 M1 功能不存在 |
| UI U-11 | `mcm-app/src/api.rs:894-907` | 「重試」不是續傳，是整個工作從頭跑；已搬走的檔會報錯、衝突要重問一次 | 按重試，全部重來一遍 |
| UI U-12 | `mcm-gui/ui/`（grep `retention\|hub` 零命中） | 樞紐 7 天保留／移出／「只在雲端」清單在 GUI 沒有任何介面；兩個共用本機夾的同步組也沒有共用狀態 | 樞紐狀態看不見、改不了 |
| UI U-13 | `mcm-gui/ui/dialogs.js:100-135`、`mcm-app/src/xfer.rs:349-357` | 衝突對話框只給大小＋時間、沒有內容比對依據；「其餘都這樣做」鎖定後看不見、不能反悔（註：按隱私規則，修法不要改成讀檔案內容比對，改成大小／時間＋「看不出來就說看不出來」） | 要在盲目下決定覆蓋還是保留 |

### §3.3 P2（37 條）

| ID | 位置 | 問題 |
|---|---|---|
| SYNC S-06 | `src/sync/breaker.rs:82-139`、`src/sync/guard.rs:90-97,116` | 保險絲缺口：基數排除、分母縮水、整輪停擺、批准被預覽消耗 |
| SYNC S-07 | `src/sync/retention.rs:43-50`、`src/sync/confirm.rs` | 沒有時鐘跳變偵測；往前撥立刻滿足 10 分鐘間隔並過期 1 小時寬限 |
| SYNC S-08 | `mcm/src/localfs.rs:355-450`、`mcm-app/src/cloudstore.rs:197-240` | 資料夾不是項目：空資料夾不同步、檔案↔資料夾互換有缺口 |
| SYNC S-09 | 全樹（無檔案 ID／節點 ID） | 改名／搬移偵測不存在：改名＝回收＋重傳，大改名觸發保險絲停擺 |
| SYNC S-10 | `mcm/src/engine.rs:501-570` | 傳輸驗證用串流雜湊，不重讀暫存檔；無雜湊傳輸的驗證只有大小 |
| SYNC S-11 | `mcm/src/localfs.rs:138-162,495-520` | FAT 備援路徑當機後，在正式路徑留下 0 位元組佔位檔 |
| SYNC S-12 | `mcm/src/localfs.rs:300-352` | 回收搬後複驗只看大小＋mtime，不看雜湊 |
| SYNC S-13 | `mcm/src/localfs.rs:280-297`、`mcm/src/hashcache.rs` | 雜湊快取：同大小＋還原 mtime 的改動會被當成沒變 |
| SYNC S-14 | `src/sync/guard.rs:99-130`、`mcm/src/engine.rs:262-330` | 預覽也會推進確認帳本、消耗保險絲批准（目前每輪新建 Session，僅潛在） |
| SYNC S-16 | `mcm/src/engine.rs`（`exec`） | 生產執行器動手前不複查樞紐狀態（目前 Plain 模式無影響，潛在） |
| SYNC C-08 | `mcm-app/src/rclone.rs:45`、`mcm-app/src/remote.rs:308-340` | `sync/move` 在白名單內：目錄搬移會刪除來源檔案與空目錄；白名單註解說「永遠不叫 rclone 刪除東西」是錯的 |
| SYNC C-09（疑似） | `mcm/src/localfs.rs:138-162` | `move_no_replace` 備援路徑在失敗時可能刪掉目的地一個 0 位元組檔案（窗口極窄，需另一個程序配合） |
| TR T-08 | `mcm-app/src/ytdlp.rs:run` | yt-dlp 的 Deno 從不預檢；YouTube 失敗只在下載中途用 cryptic 錯誤報出來 |
| TR T-10 | `mcm-app/src/rclone.rs:211-219,186-204` | rcd `--rc-pass` 在命令列上；`reap_orphan` 憑 PID 檔殺程序，不驗證那個 PID 是不是 rclone |
| TR T-11（疑似） | `mcm-app/src/rclone.rs:271-299`、`mcm-app/src/xfer.rs:430-450` | MEGA 3 秒指令間隔沒有強制執行；`job/status` 每 5–300ms 輪詢，列表／統計不限流 |
| TR T-13 | （缺失；§2.6） | iTunes 自動化完全沒有程式碼——「絕不替使用者按確認」的規則沒有實作可以審（M3 未做，是缺口不是 bug） |
| TR T-14（疑似） | `mcm-app/src/xfer.rs:scan,rc_file` | Google 原生文件（沒大小、沒雜湊）走 `xfer` 傳輸：大小為 0，可能誤報「出現了」失敗 |
| TR C-05c | `mcm-app/src/rclone.rs:4-6,45` | 白名單文件字串過度宣稱（「永遠不刪除」），但 `sync/move`＋`delete_staging` 確實會刪來源／暫存檔 |
| TR C-06 | `mcm-app/src/rclone.rs:302-314` | `delete_staging` 經 `rc_unchecked` 繞過白名單（只有名字格式關卡保護）；未來呼叫者會默默繼承繞過 |
| TR C-07（疑似） | `mcm-app/src/api/dl.rs:581-592` | PikPak `decompress` 沒傳覆寫控制；同名檔案可能被原地覆寫（需用 rclone 1.76 實測） |
| TR T-15 | `mcm-app/src/xfer.rs:rc_file`、`mcm-app/src/jobs.rs:checkpoint` | 暫停在 rclone 迴圈內不被檢查（只在檔案之間有效）；取消是立即中斷檔案——「在傳的先傳完」只對暫停偶然成立 |
| TR T-16 | `mcm-app/src/accounts.rs:note`、`mcm-app/src/rclone.rs:version()` | 沒有強制最低 rclone 版本（PikPak 要 ≥1.62，只有一行提示字串） |
| TEST BUG-3 | README／upload.md | 文件數字漂移：測試總數、隨機世界數、30 倍時間與世界數（見 §1） |
| UI U-14 | `mcm-gui/ui/util.js`、`mcm-gui/ui/transfers.js:150-165` | ETA 沒有「天」單位、速度為 0 時沒有「停滯」提示；長掃描期間只有不定進度條、沒有已掃數量 |
| UI U-15 | `mcm-gui/ui/app.js:150-160`、README | 灰色「下一版」按鈕本身清楚，但只有 hover 提示；README 還寫下載中心「還沒做」，其實已做（文件漂移） |
| UI U-16 | `mcm-gui/ui/app.css` | 無障礙：淺色 `--faint` 對比約 2.9:1、深色約 3.5:1（低於 WCAG AA 4.5:1）；按鈕沒有可見 focus 框；對話框無 `aria-labelledby` |
| UI U-17 | `mcm-app/src/jobs.rs:17,400-403`、`mcm-app/src/xfer.rs:659-690` | 不論 `max_jobs` 設多少，永遠先開 8 條工作執行緒；每工作又開多條傳檔執行緒；沒有 CPU 核心數／保留核心概念 |
| UI U-18 | `mcm-app/src/jobs.rs:18,663`、`mcm-gui/ui/sync.js` | 傳輸面板只留最近 500 個已完成工作，舊紀錄靜靜消失；同步執行紀錄上限 200 筆 |
| UI U-19 | `mcm-app/src/jobs.rs:20,733-800`、`mcm-gui/ui/transfers.js:110-140` | 傳輸面板每 250ms 整表重建 DOM；工作一多就浪費 |
| UI U-20 | `mcm-gui/ui/sync.js:230-260` | 待處理問題「相同原因全部套用」沒有逐項確認、沒有反悔；`keep_both` 會把可能相同的檔案也改名成重複檔 |
| UI U-21 | `mcm-gui/ui/sync.js:195-228` | 問題列只顯示大小＋時間，沒有雜湊、沒有誰新誰舊的提示（註：按隱私規則，不要改成讀檔案內容；改成大小／時間＋「看不出來」） |
| UI U-22 | 全程式碼 grep `sleep\|PowerRequest\|SetThreadExecutionState` 零命中 | 睡眠：沒有 `SetThreadExecutionState` 防睡眠；也沒有匯出 `.bat` 給工作排程器喚醒的介面（§2.9 承諾的作法） |
| UI U-23 | `mcm-gui/src/main.rs`（`CloseRequested`、`shutdown(5s)`） | 關視窗進系統匣只看「忙碌或有排程」；結束時只等 5 秒，傳一半的大檔照樣被砍，收尾靠下次開機 |
| UI U-24 | `mcm-app/src/api.rs:307-335`、`mcm-gui/ui/settings.js:17-24` | 「登入 Windows 時啟動」在 Linux 上是個會報錯的開關（toggle 先翻面、後端才說不支援，狀態不同步） |
| UI U-25 | `mcm-gui/ui/i18n.js:960-964` | `t()` 缺 key 時直接顯示 key 原文（如 `dl.route.x`）；目前動態 key 經抽查齊全，但沒有防呆測試 |
| UI U-26 | `mcm-app/src/schedule.rs`（`Once::next_after` 回 `None`）、`mcm-gui/ui/sync.js:100-105` | 「一次」排程跑完後沒有「已執行」狀態，下次時間直接消失，使用者不知道它跑過了沒 |
| UI U-27 | `mcm-gui/ui/i18n.js:149,624` | Delete 確認對話框的文案寫「同一顆碟上的 .mc-recycle」，雲端項目其實是進帳號下的 `.mc-recycle`，文案是錯的 |
| UI U-28 | `mcm-app/src/downloads.rs:281-287`、`mcm-gui/ui/downloads.js:215-225` | 下載中心「移除」只刪任務紀錄、不刪檔案；使用者以為清掉了、其實檔案還在佔空間（只靠 `dl_cache_hours` 掃） |
| UI C-2 | `mcm-gui/ui/dialogs.js:100-135` | 衝突「取代」按鈕有說「舊的進回收」，但沒說可還原、在哪裡、永久保留（對比 Delete 確認框寫得很完整） |
| UI C-3 | `mcm-gui/ui/sync.js`（待處理問題按鈕） | 「保留 A／保留 B」按下去就把另一邊回收了，UI 一個字都沒提回收 |

> 註：上面 P1 表裡的 TR T-09b／T-09c／T-09d 與 §3.1 的 T-09a 是同一個憑證簇，修法要一起做（設定加密＋命令列不帶憑證＋移除時不留明文備份）。

---

## §4 已驗證沒問題的項目（審查時確認的優點，值得保留）

- **決策表本身是對的**（有基準＋一側沒變＋另一側消失 → 回收），基準兩側各記一份，雜湊分種類、只在同一種之間比。
- **保險絲數字是對的**：>50%（剛好 50% 不跳）、基數 ≥10 個才檢查；`approve_next_round` 是一次性批准。
- **確認數字真的有實作**（`ConfirmPolicy::standard`：2 次、10 分鐘、1 小時寬限），問題是生產路徑沒用它，不 是數字不存在。
- **掃描失敗＝整輪中止、零動作；**「讀不到」不當成「空的」；同名多份／只差大小寫／檔案與資料夾同名的路徑整組原封不動、零動作、列問題。
- **意圖日誌先寫、暫存檔驗證、基準最後寫**的順序是對的；`MoveProof` 不可複製／一次有效，有文件測試鎖住。
- **傳輸不覆蓋**（§0.2 第 2 項）、**rclone 白名單**、**回收永久保留可還原**（§0.3）。
- **測試的測試是真的：** `tests/guards.rs` 31 個（含對照組）全部通過；`laws.rs` 16 個、`laws_guard.rs` 10 個全部通過；崩潰掃描有最小崩潰點數斷言，空轉會直接報錯。
- **隨機世界與崩潰掃描實跑通過：** 預設約 10,000 個世界、30 倍約 300,000 個世界，11/11 通過；`mcm` 隨機世界與崩潰測試也全綠。
- **UI 做得好的地方：** Delete 確認框寫得很完整（進回收、可還原、永久保留）；傳輸安全鏈（暫存 → fsync → MD5 → 不覆蓋改名）是對的；預覽功能本身存在，只是它會覆寫上次結果（U-04）。

---

## §5 Windows 未實測／真實雲端未測的缺口（專節）

### §5.1 Windows 上還沒跑過（README 自己承認）
- 檔案系統（NTFS／exFAT）、長路徑、檔案被占用、系統匣、拖放，都要使用者實測。UI 組列出的首次執行最可能出事的三件事：
  1. **啟動／常駐：** Win10 沒有 WebView2、系統匣圖示被 Windows 預設隱藏、開機啟動靠 shell-out `reg add`、結束時只等 5 秒就砍掉傳一半的大檔（`mcm-gui/src/main.rs`）。
  2. **長路徑：** `\\?\` 前綴邏輯（`loc.rs:91-111`）與 rclone 本機後端的互動未驗證；`names.rs` 的 259 字元檢查在已開啟長路徑的系統上會誤判合法路徑。
  3. **檔案被占用：** OneDrive 佔位檔、防毒軟體、檔案總管預覽鎖定會造成大量傳輸／同步失敗，沒有鎖定檔案重試，錯誤訊息含糊（「沒有權限或正在使用中」）。
- 其他 Windows-only 路徑：iTunes COM 自動化（完全沒程式碼）、登錄機碼開機啟動、`.bat` 匯出給工作排程器喚醒（沒有介面）、拖到檔案總管才開始下載（`dragDropEnabled: false`，完全沒做）。

### §5.2 真實雲端都沒有測過（README 自己承認）
- Google Drive、OneDrive、Dropbox、PikPak、MEGA、百度**全部沒有用真實帳號測過**。這次審查也一樣：沒有登入任何真實帳號。雲端測試用的是 rclone 的 alias／memory remote。
- 各雲的已知差異只在文件與程式碼層面核對過，沒有實測：Google Drive 共用雲端硬碟＋`--fast-list` 列表延遲約 1 小時、PikPak 沒有公開 API 且登入流程會變、MEGA 沒有雜湊／修改時間、百度並行硬限制與轉存只能存到目前資料夾、OneDrive QuickXorHash／Dropbox content_hash 的本機計算（有測試向量，但沒有真實雲端對照）。
- **TeraBox（本次審查範圍外，但使用者正在轉移的目標）：** rclone 沒有原生 TeraBox 後端，TeraBox 也沒有官方 WebDAV／公開 API。不能直接把本報告的 rclone 結論套用到 TeraBox；要另外確認 OpenList／Air Explorer 的做法或瀏覽器上傳。這不影響本報告的 bug 清單，但影響「PikPak → TeraBox」那批轉移的實作路線。

### §5.3 其他未驗證的宣稱
- 變異測試 224／223 抓到：未重跑（要 35–50 分鐘，且基準指令被 GTK 擋住）。
- rclone-check 零不符的 Go 對照：未重跑（沒裝 Go）。
- UI smoke test：跑不起來（缺 Playwright／Chromium）。
- 30 倍隨機世界的「約 1 分鐘」：在這台 VM 要 312 秒，是硬體相關數字。
- PikPak `decompress` 覆寫行為、百度 `cd` 跨程序殘留：標「疑似」，需用 rclone 1.76／BaiduPCS-Go 實測才能定案。

---

## §6 修復順序建議（先修什麼）

1. **P0 一批（7 條，全部先修，修完才能說穩定）：** §2 Top 5 ＋ C-02＋C-03。每一條都要配測試（報告裡每條都寫了要補的測試），而且要先在舊碼上確認測試會失敗再修（沿用 upload.md 的修法規則）。
2. **憑證簇一起修：** T-09a（明文備份）＋T-09b（擺渡密碼明文）＋T-09c（BDUSS／STOKEN 在命令列）＋T-09d（`rclone.conf` 從不加密）。不要只修其中一個。
3. **P1 傳輸控制：** T-01 取消、T-03 429/503 退讓、T-12 離線任務狀態、T-04 無雜湊雲端要誠實標示驗證等級。這些是「使用者以為停了／以為完了，其實沒有」的問題。
4. **P1 同步保護：** S-01 帳本持久化、S-02 側向錯位、S-03 確認窗短於列表延遲、S-04 排除規則變更、S-15 鏡像目錄版本檢查。
5. **P1 UI 誠實度：** U-02 Esc、U-04 預覽覆寫、U-11 重試、U-03 暫停狀態、U-13／U-21 衝突依據（按隱私規則改成大小／時間＋「看不出來」）。
6. **P2 與文件：** Clippy `baidu.rs:76`（一 token）、文件數字漂移、時段表死程式碼（要嘛接上、要嘛從文件刪掉承諾）、UI smoke test 環境（Playwright／Chromium）與 `cargo test --workspace` 的 GTK 依賴（裝 `libgtk-3-dev` 或把 `mcm-gui` 排除在預設測試之外）。
7. **接線前置條件（不要先接）：** 樞紐移出（C-06）與 iTunes 自動化（T-13）在接線之前，先落地持久化日誌＋明確 opt-in＋回收優先（移出），以及「絕不替使用者按確認」的實作與測試。

---

## 附錄

### A. 分工報告（詳細證據在這裡）
- [transfer-rclone-findings.md](sandbox://workspace/multicloud-review/work/transfer-rclone-findings.md) — 傳輸／rclone／帳號／安全，25 條
- [sync-engine-findings.md](sandbox://workspace/multicloud-review/work/sync-engine-findings.md) — 同步引擎，25 條（9 項約法＋16 項引擎）
- [ui-perf-findings.md](sandbox://workspace/multicloud-review/work/ui-perf-findings.md) — UI／效能／使用者角度，29 條
- [test-results.md](sandbox://workspace/multicloud-review/work/test-results.md) — 實跑測試，500 行；日誌在 `work/logs/`（`cargo-test-3crates.log`、`cargo-clippy-3crates.log`、`cargo-test-workspace.log` 等）

### B. 方法與限制
- 靜態審查為主，實跑測試為輔；沒有修改原始碼，沒有登入真實雲端帳號，沒有讀取任何使用者的雲端檔案內容（只列檔名／路徑／大小作複製所需，驗證用大小／時間）。
- 這台電腦是 Linux，產品目標是 Windows；Windows-only 路徑只讀程式碼、沒有執行。第一次 Windows 實測的風險見 §5.1。
- 「疑似、需驗證」的項目在表裡有標註，不要當成已確定的 bug。
- 本報告只寫程式碼和優化＋使用者角度的回饋，不寫商業模式、收費、行銷。

*—— 報告完成。原始碼未修改。*
