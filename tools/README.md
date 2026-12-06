# tools

驗證用的工具，不屬於產品程式。

## mutation — 手工變異測試

對 crate 的複本逐一注入已知錯誤（`mutants.py`，224 個），看測試抓不抓得到。每個變異跑 `cargo test --all-targets`，全過才再跑 `cargo test --doc`（文件測試不在 `--all-targets` 裡；「移出證明不能複製」只有它鎖得住）。單路約 35～50 分鐘；兩顆核心可以把 `MUTANTS` 切成兩半各跑一路（工作目錄要分開），約 18 分鐘。

```text
python3 -I tools/mutation/mutate.py . tools/mutation/mutants.py <工作目錄>
```

- 結果 `killed` 才是好的；`SURVIVED` 要逐一判斷是測試有洞，還是改了等於沒改。
- `X5` 是對照組（故意放的無害改動），**應該**存活；其餘 223 個都要 `killed`。
- 每個變異都以「整段原文必須恰好出現一次」比對；原始碼改了導致比對失敗會標 `BAD-PATTERN`，要把 `old` 改到新程式碼上（不是刪掉那個變異體）。

## rclone-check — 跟 rclone 原始碼逐筆對照

`fs/` 是 rclone（MIT，見 `fs/COPYING`）的 `sizesuffix.go`、`bwtimetable.go` 原樣複製（commit 81e7372，2026-10-20）。
用它真正的解析函式檢查我們產生的限速字串與時段表求值。需要 Go 1.24 以上。

```text
cargo run -q --example rate_dump > rates.txt
(cd tools/rclone-check && go run . < ../../rates.txt)            # 速率字串：期望「不符 0 筆」

cargo run -q --example timetable_dump > tt.txt
(cd tools/rclone-check && go run ./tt < ../../tt.txt)            # 時段表：期望「不符 0 次」
```

對照本身也驗過會報錯：把資料的星期、分鐘或上下行故意錯開，檢查程式會回報不符。
