"""下載中心介面測試：貼連結預覽、加入、進度與階段、完成後在窗格打開、失敗重試與移除、書籤匯入、工具清單、設定，
用 Chromium 實際點按。下載來源是本機的假網站，不連外網。

用法（在工作區根目錄）：
    cargo build -p mcm-app --features devserver --bin mcm-devserver
    python3 mcm-gui/tests/ui_downloads.py [截圖資料夾]
"""

import http.server
import json
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from playwright.sync_api import sync_playwright, expect

ROOT = Path(__file__).resolve().parents[2]
SERVER = ROOT / "target" / "debug" / "mcm-devserver"
UI = ROOT / "mcm-gui" / "ui"
SHOTS = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(tempfile.mkdtemp(prefix="mcm-dl-shots-"))
SHOTS.mkdir(parents=True, exist_ok=True)

BIG = bytes((i * 7 + 3) % 256 for i in range(1_500_000))
FILES = {
    "/files/報告.pdf": b"%PDF-1.4 fake report",
    "/files/a.bin": bytes(range(256)) * 400,
    "/files/clip.mp4": b"\x00\x00\x00\x18ftypmp42" + b"v" * 50_000,
    "/files/slow.bin": BIG,
}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        from urllib.parse import unquote
        path = unquote(self.path.split("?")[0])
        if path == "/page":
            body = '<html><body><h1>影片</h1><video src="/files/clip.mp4"></video></body></html>'.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        data = FILES.get(path)
        if data is None:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if path == "/files/slow.bin":
            for i in range(0, len(data), 16384):
                try:
                    self.wfile.write(data[i:i + 16384])
                except Exception:
                    return
                time.sleep(0.03)
        else:
            self.wfile.write(data)


def wait_for(pred, timeout=30.0, what="條件"):
    end = time.time() + timeout
    while time.time() < end:
        if pred():
            return
        time.sleep(0.05)
    raise AssertionError(f"等不到：{what}")


def main():
    tmp = Path(tempfile.mkdtemp(prefix="mcm-dl-ui-"))
    errors = []
    proc = None
    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    web = f"http://127.0.0.1:{httpd.server_address[1]}"
    try:
        dl = tmp / "下載"
        data = tmp / "data"
        cloud = tmp / "cloud"
        for d in (dl, data, cloud):
            d.mkdir(parents=True)
        cfg = tmp / "config"
        (cfg / "rclone").mkdir(parents=True)
        (cfg / "rclone" / "rclone.conf").write_text(f"[cloud]\ntype = alias\nremote = {cloud}\n")
        (cfg / "settings.json").write_text(json.dumps({
            "left": {"fs": "local", "path": str(data)},
            "right": {"fs": "local", "path": str(data)},
            "theme": "light",
            "download_dir": str(dl),
        }))
        bm = tmp / "bookmarks.html"
        bm.write_text(f"""<!DOCTYPE NETSCAPE-Bookmark-file-1>
<DL><p>
<DT><H3>下載</H3>
<DL><p>
<DT><A HREF="{web}/files/a.bin">a</A>
<DT><A HREF="{web}/files/%E5%A0%B1%E5%91%8A.pdf">報告</A>
</DL><p>
<DT><A HREF="https://example.com/blog">部落格</A>
<DT><A HREF="javascript:void(0)">小程式</A>
</DL><p>""", encoding="utf-8")
        proc = subprocess.Popen(
            [str(SERVER), "--ui", str(UI), "--port", "0", "--config", str(cfg), "--state", str(tmp / "state")],
            stdout=subprocess.PIPE, text=True,
        )
        url = proc.stdout.readline().strip()
        with sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page(viewport={"width": 1440, "height": 900})
            page.on("console", lambda m: errors.append(f"console.{m.type}: {m.text}") if m.type == "error" else None)
            page.on("pageerror", lambda e: errors.append(f"pageerror: {e}"))
            page.goto(url, timeout=30000)
            page.wait_for_selector("body[data-ready='1']", timeout=15000)
            try:
                run(page, web, dl, cloud, bm)
            except Exception:
                import traceback
                traceback.print_exc()
                print("主控台錯誤：", errors)
                try:
                    page.screenshot(path=str(SHOTS / "FAIL.png"), timeout=5000)
                except Exception as e:
                    print("（失敗畫面截不到：", e, "）")
                raise
            browser.close()
    finally:
        httpd.shutdown()
        if proc:
            proc.terminate()
            proc.wait(timeout=5)
        shutil.rmtree(tmp, ignore_errors=True)
    assert not errors, "\n".join(errors)
    print(f"下載中心介面測試通過；截圖在 {SHOTS}")


def run(page, web, dl, cloud, bm):
    nav = page.locator("#nav button[data-page='downloads']")
    expect(nav).to_be_enabled()
    nav.click()
    root = page.locator("#page-downloads")
    expect(root.locator(".empty-state")).to_contain_text("沒有進行中的下載")

    # 1. 貼連結：預覽分類、路線與問題
    root.locator("button[data-act='add']").click()
    dlg = page.locator(".dialog")
    expect(dlg.locator("input[data-key='dest']")).to_have_value(str(dl))
    links = "\n".join([
        f"{web}/files/a.bin",
        f"{web}/page",
        f"{web}/files/%E5%A0%B1%E5%91%8A.pdf",
        "https://mypikpak.com/s/VNabc",
    ])
    dlg.locator("textarea[data-key='links']").fill(links)
    expect(dlg.locator(".dl-pv")).to_have_count(4)
    expect(dlg.locator(".dl-pv[data-kind='pikpak_share']")).to_have_class("dl-pv bad")
    expect(dlg.locator(".dl-pv[data-kind='pikpak_share'] button")).to_contain_text("在瀏覽器打開")
    expect(dlg.locator(".dl-pv[data-kind='page']")).to_contain_text("會試著找頁面裡的影音或檔案")
    expect(dlg.locator(".dl-media")).to_be_visible()  # 有網頁：顯示影音選項
    expect(dlg.locator("button[data-act='submit']")).to_have_text("加入 3 個")
    page.screenshot(path=str(SHOTS / "d01-add-preview.png"))
    dlg.locator("button[data-act='submit']").click()
    expect(page.locator(".dialog")).to_have_count(0)

    # 2. 完成：檔案在下載資料夾、出現在「已完成」
    wait_for(lambda: (dl / "a.bin").exists() and (dl / "clip.mp4").exists() and (dl / "報告.pdf").exists(), what="三個檔案下載完")
    assert (dl / "a.bin").read_bytes() == FILES["/files/a.bin"]
    assert not [x for x in dl.iterdir() if x.name.startswith(".mcm-partial-")], "工作資料夾要收掉"
    root.locator("button[data-filter='done']").click()
    expect(root.locator(".dl-row[data-stage='done']")).to_have_count(3)
    row = root.locator(".dl-row", has_text="clip.mp4")
    expect(row.locator(".dl-stage.done").first).to_be_visible()
    page.screenshot(path=str(SHOTS / "d02-done.png"))
    # 在窗格裡打開
    row.locator("button[data-act='show']").click()
    expect(page.locator("#page-files")).to_be_visible()
    wait_for(lambda: page.evaluate("window.__mcm.active.loc.path") == str(dl), what="窗格打開下載資料夾")

    # 3. 雲端目的地＋慢的下載：看得到進度與階段，暫停再繼續
    page.locator("#nav button[data-page='downloads']").click()
    root.locator("button[data-act='add']").click()
    dlg = page.locator(".dialog")
    dlg.locator("textarea[data-key='links']").fill(f"{web}/files/slow.bin")
    dlg.locator("input[data-key='dest']").fill("cloud:收件匣")
    expect(dlg.locator(".dl-pv")).to_have_count(1)
    dlg.locator("button[data-act='submit']").click()
    root.locator("button[data-filter='active']").click()
    active = root.locator(".dl-row[data-stage='downloading']")
    expect(active).to_have_count(1, timeout=15000)
    expect(active.locator(".dl-stage[data-stage='uploading']")).to_be_visible()  # 雲端：多了上傳、驗證
    expect(active.locator(".bar")).to_be_visible()
    active.locator("button[data-act='pause']").click()
    expect(active.locator("button[data-act='resume']")).to_be_visible(timeout=10000)
    page.screenshot(path=str(SHOTS / "d03-paused.png"))
    active.locator("button[data-act='resume']").click()
    wait_for(lambda: (cloud / "收件匣" / "slow.bin").exists() and (cloud / "收件匣" / "slow.bin").stat().st_size == len(BIG), timeout=60, what="上傳到雲端")
    assert (cloud / "收件匣" / "slow.bin").read_bytes() == BIG

    # 4. 失敗：顯示原因、重試、移除
    root.locator("button[data-act='add']").click()
    dlg = page.locator(".dialog")
    dlg.locator("textarea[data-key='links']").fill(f"{web}/files/missing.zip")
    expect(dlg.locator(".dl-pv")).to_have_count(1)
    dlg.locator("button[data-act='submit']").click()
    root.locator("button[data-filter='failed']").click()
    bad = root.locator(".dl-row[data-stage='failed']")
    expect(bad).to_have_count(1, timeout=15000)
    expect(bad.locator(".dl-msg.bad")).to_contain_text("404")
    bad.locator("button[data-act='retry']").click()
    expect(root.locator(".dl-row[data-stage='failed']")).to_have_count(1, timeout=15000)
    page.screenshot(path=str(SHOTS / "d04-failed.png"))
    root.locator(".dl-row[data-stage='failed'] button[data-act='remove']").click()
    page.locator(".dialog .dlg-f button.primary").click()
    expect(root.locator(".dl-row")).to_have_count(0)

    # 5. 書籤匯入：一般網頁預設不勾
    root.locator("button[data-act='bookmarks']").click()
    dlg = page.locator(".dialog")
    dlg.locator("input[data-key='bm-path']").fill(str(bm))
    dlg.locator("button[data-act='read']").click()
    expect(dlg.locator(".dl-bm")).to_have_count(3)
    expect(dlg).to_contain_text("共 3 個網址")
    expect(dlg.locator(".dl-bm[data-kind='page'] input")).not_to_be_checked()
    expect(dlg.locator("button[data-act='submit']")).to_have_text("加入 2 個")
    page.screenshot(path=str(SHOTS / "d05-bookmarks.png"))
    dlg.locator("button[data-act='submit']").click()
    wait_for(lambda: (dl / "a (2).bin").exists() and (dl / "報告 (2).pdf").exists(), what="書籤裡的檔案下載完（同名兩個都留）")

    # 6. 工具清單（不連網，不按安裝）
    root.locator("button[data-act='tools']").click()
    dlg = page.locator(".dialog")
    expect(dlg.locator(".dl-tool")).to_have_count(4)
    expect(dlg.locator(".dl-tool[data-tool='yt-dlp']")).to_contain_text("影音網站下載")
    page.screenshot(path=str(SHOTS / "d06-tools.png"))
    dlg.locator(".dlg-f button.primary").click()

    # 7. 百度登入：沒裝 BaiduPCS-Go 時提醒先裝
    root.locator("button[data-act='baidu']").click()
    dlg = page.locator(".dialog")
    expect(dlg.locator(".banner")).to_contain_text("要先安裝 BaiduPCS-Go")
    expect(dlg.locator(".dlg-f button.primary")).to_be_disabled()
    dlg.locator(".dlg-f button", has_text="取消").click()

    # 8. 設定頁有下載中心的設定
    page.locator("#nav button[data-page='settings']").click()
    expect(page.locator("#page-settings")).to_contain_text("下載中心")
    expect(page.locator("#page-settings input[data-key='download_dir']")).to_have_value(str(dl))
    cache = page.locator("#page-settings input[data-key='dl_cache_hours']")
    expect(cache).to_have_value("168")
    cache.fill("24")
    cache.dispatch_event("change")
    wait_for(lambda: page.evaluate("window.__mcm.settings.dl_cache_hours") == 24, what="設定存好")


if __name__ == "__main__":
    main()
