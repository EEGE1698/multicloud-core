"""介面冒煙測試：啟動 mcm-devserver（同一套後端、同一份前端），用 Chromium 實際點按。

用法（在工作區根目錄）：
    cargo build -p mcm-app --features devserver --bin mcm-devserver
    python3 mcm-gui/tests/ui_smoke.py [截圖資料夾]

檢查：主控台沒有錯誤；複製、衝突對話框、拖放、新資料夾、改名、放進回收區、還原、同步頁（新增、預覽、同步、
待處理問題處理）、設定（語言、主題）都真的作用在檔案系統上。
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from playwright.sync_api import sync_playwright, expect

ROOT = Path(__file__).resolve().parents[2]
SERVER = ROOT / "target" / "debug" / "mcm-devserver"
UI = ROOT / "mcm-gui" / "ui"
SHOTS = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(tempfile.mkdtemp(prefix="mcm-shots-"))
SHOTS.mkdir(parents=True, exist_ok=True)


def pick(pane, name):
    """清單是虛擬捲動：畫面外的列不在 DOM 裡。用篩選框找到它、點選，再清掉篩選（選取會保留）。"""
    f = pane.locator(".filter")
    f.fill(name)
    pane.locator(".row", has_text=name).first.click()
    f.fill("")
    pane.locator(".list").focus()


def wait_for(pred, timeout=15.0, what="條件"):
    end = time.time() + timeout
    while time.time() < end:
        if pred():
            return
        time.sleep(0.05)
    raise AssertionError(f"等不到：{what}")


def main():
    tmp = Path(tempfile.mkdtemp(prefix="mcm-ui-"))
    data = tmp / "data"
    a, b = data / "A", data / "B"
    for d in (a / "相片" / "2026", b, data / ".mc-recycle"):
        d.mkdir(parents=True)
    (a / "報告.docx").write_bytes(b"report v1")
    (a / "影片.mp4").write_bytes(os.urandom(300_000))
    (a / "notes.txt").write_text("hello")
    (a / "搬我.txt").write_text("move me")
    (a / "相片" / "2026" / "IMG_0001.jpg").write_bytes(os.urandom(5000))
    for i in range(40):
        (a / f"file{i:02d}.dat").write_bytes(b"x" * (i * 100))
    cfg = tmp / "config"
    cfg.mkdir()
    (cfg / "settings.json").write_text(json.dumps({
        "left": {"fs": "local", "path": str(a)},
        "right": {"fs": "local", "path": str(b)},
        "theme": "light",
    }))
    proc = subprocess.Popen(
        [str(SERVER), "--ui", str(UI), "--port", "0", "--config", str(cfg), "--state", str(tmp / "state")],
        stdout=subprocess.PIPE, text=True,
    )
    global url
    url = proc.stdout.readline().strip()
    assert url.startswith("http://127.0.0.1:"), url
    errors = []
    try:
        with sync_playwright() as p:
            browser = p.chromium.launch()
            page = browser.new_page(viewport={"width": 1440, "height": 900}, device_scale_factor=1)
            page.on("console", lambda m: errors.append(f"console.{m.type}: {m.text}") if m.type == "error" else None)
            page.on("pageerror", lambda e: errors.append(f"pageerror: {e}"))
            try:
                run_steps(page, a, b, data, errors)
            except Exception:
                import traceback
                traceback.print_exc()
                print("主控台錯誤：", errors)
                try:
                    page.screenshot(path=str(SHOTS / "FAIL.png"), timeout=5000)
                except Exception as e:  # 截圖失敗不要蓋掉原本的錯誤
                    print("（失敗畫面截不到：", e, "）")
                raise
            browser.close()
    finally:
        proc.terminate()
        proc.wait(timeout=5)
        shutil.rmtree(tmp, ignore_errors=True)
    assert not errors, "\n".join(errors)
    print(f"介面冒煙測試通過；截圖在 {SHOTS}")


def run_steps(page, a, b, data, errors):
    if True:
        if True:
            # 這個容器裡的 Chromium 偶爾冷啟動很慢：第一次載入逾時就重來一次（載入本身的速度另外量過，約 0.2 秒）。
            try:
                page.goto(url, timeout=20000)
            except Exception:
                print("（第一次載入逾時，重試）")
                page.goto(url, timeout=30000)
            page.wait_for_selector("body[data-ready='1']", timeout=15000)
            left = page.locator("#pane-left")
            right = page.locator("#pane-right")
            expect(left.locator(".row", has_text="相片")).to_be_visible()
            page.screenshot(path=str(SHOTS / "01-main.png"))

            # 1. 選一個檔案，按「複製到另一邊」
            pick(left, "notes.txt")
            left.locator("button.tbtn[title='複製到另一邊']").click()
            wait_for(lambda: (b / "notes.txt").exists(), what="notes.txt 複製到 B")
            expect(right.locator(".row", has_text="notes.txt")).to_be_visible()

            # 2. 再複製一次：衝突對話框 → 兩個都保留
            pick(left, "notes.txt")
            left.locator("button.tbtn[title='複製到另一邊']").click()
            dlg = page.locator(".dialog")
            expect(dlg).to_contain_text("目的地已經有")
            page.screenshot(path=str(SHOTS / "02-conflict.png"))
            dlg.locator("button", has_text="兩個都保留").click()
            wait_for(lambda: (b / "notes (2).txt").exists(), what="notes (2).txt")

            # 3. 拖放（跟檔案總管一樣）：同一顆碟＝搬移；按住 Ctrl＝複製。游標旁顯示會做什麼。
            left.locator(".filter").fill("搬我")
            left.locator(".row", has_text="搬我.txt").hover()
            page.mouse.down()
            box = right.locator(".list").bounding_box()
            page.mouse.move(box["x"] + 200, box["y"] + 250, steps=6)
            expect(page.locator("#drag-label")).to_contain_text("搬移到")
            page.screenshot(path=str(SHOTS / "03-drag-move.png"))
            page.mouse.up()
            left.locator(".filter").fill("")
            wait_for(lambda: (b / "搬我.txt").exists() and not (a / "搬我.txt").exists(), what="同一顆碟拖放＝搬移")
            expect(page.locator("#drag-label")).to_be_hidden()
            left.locator(".filter").fill("報告")
            page.keyboard.down("Control")
            left.locator(".row", has_text="報告.docx").drag_to(right.locator(".list"))
            page.keyboard.up("Control")
            left.locator(".filter").fill("")
            wait_for(lambda: (b / "報告.docx").exists(), what="Ctrl＋拖放＝複製")
            assert (a / "報告.docx").exists(), "Ctrl 拖放是複製，來源還在"

            # 4. 新資料夾（右邊）
            right.locator(".list").click(position={"x": 200, "y": 300})
            right.locator("button.tbtn[title='新資料夾']").click()
            inp = page.locator(".dialog input")
            inp.fill("新的資料夾")
            inp.press("Enter")
            wait_for(lambda: (b / "新的資料夾").is_dir(), what="新資料夾")

            # 5. F2 改名
            pick(right, "notes (2).txt")
            page.keyboard.press("F2")
            inp = page.locator(".dialog input")
            inp.fill("改名.txt")
            inp.press("Enter")
            wait_for(lambda: (b / "改名.txt").exists() and not (b / "notes (2).txt").exists(), what="改名")

            # 6. Delete → 確認 → 進回收區
            pick(right, "改名.txt")
            page.keyboard.press("Delete")
            expect(page.locator(".dialog")).to_contain_text("放進回收區")
            page.screenshot(path=str(SHOTS / "03-recycle-confirm.png"))
            page.locator(".dialog button.primary").click()
            wait_for(lambda: not (b / "改名.txt").exists(), what="放進回收區")
            recycled = list((data / ".mc-recycle").rglob("改名.txt"))
            assert len(recycled) == 1, recycled

            # 7. 到回收區裡還原
            stamp_dir = recycled[0].parent
            right.locator(".list").focus()
            page.keyboard.press("Control+l")
            pinp = right.locator(".path-input")
            pinp.fill(str(stamp_dir))
            pinp.press("Enter")
            expect(right.locator(".banner")).to_contain_text("回收區")
            pick(right, "改名.txt")
            right.locator("button.tbtn", has_text="還原").click()
            wait_for(lambda: (b / "改名.txt").exists(), what="還原")
            page.screenshot(path=str(SHOTS / "04-recycle-area.png"))

            # 8. 搬移一個資料夾到右邊（同一顆碟：直接改名）
            right.locator(".list").focus()
            page.keyboard.press("Control+l")
            pinp = right.locator(".path-input")
            pinp.fill(str(b))
            pinp.press("Enter")
            expect(right.locator(".row", has_text="新的資料夾")).to_be_visible()
            left.locator(".row", has_text="相片").click()
            left.locator("button.tbtn[title='搬移到另一邊']").click()
            wait_for(lambda: (b / "相片" / "2026" / "IMG_0001.jpg").exists() and not (a / "相片").exists(), what="搬移資料夾")

            # 9. 同步頁：新增 A ⇄ B、預覽、同步
            page.locator("#nav button[data-page='sync']").click()
            page.locator(".page-sync button", has_text="新增同步").click()
            dlg = page.locator(".dialog")
            expect(dlg.locator("input").nth(0)).to_have_value(str(a))
            expect(dlg.locator("input").nth(1)).to_have_value(str(b))
            dlg.locator("textarea").fill("*.dat")
            page.screenshot(path=str(SHOTS / "05-add-pair.png"))
            dlg.locator("button.primary").click()
            card = page.locator(".card[data-pair]")
            expect(card).to_be_visible()
            card.locator("button", has_text="預覽").click()
            expect(card).to_contain_text("預覽：會做的事", timeout=15000)
            page.screenshot(path=str(SHOTS / "06-preview.png"))
            assert not (a / "相片").exists()
            card.locator("button.primary", has_text="同步").click()
            expect(card).to_contain_text("已經做的事", timeout=15000)
            wait_for(lambda: (a / "相片" / "2026" / "IMG_0001.jpg").exists(), what="同步把相片帶回 A")
            assert not (b / "file01.dat").exists(), "排除規則"

            # 10. 製造衝突 → 待處理問題 → 保留 A → 同步
            time.sleep(1.1)
            (a / "報告.docx").write_bytes(b"A side edit")
            (b / "報告.docx").write_bytes(b"B side edit, longer")
            card.locator("button.primary", has_text="同步").click()
            expect(card.locator(".prob")).to_be_visible(timeout=15000)
            page.screenshot(path=str(SHOTS / "07-problem.png"))
            card.locator(".prob button", has_text="保留 A 的版本").click()
            expect(card).to_contain_text("按「同步」完成")
            card.locator("button.primary", has_text="同步").click()
            wait_for(lambda: (b / "報告.docx").exists() and (b / "報告.docx").read_bytes() == b"A side edit", what="保留 A")
            assert any(p.read_bytes() == b"B side edit, longer" for p in (b / ".mc-recycle").rglob("報告.docx"))

            # 11. 傳輸面板：全部做完後「進行中」是 0（晚到的舊進度不能蓋掉「完成」），已完成分頁有東西
            expect(page.locator(".xtab").nth(0).locator(".count")).to_have_text("0", timeout=15000)
            page.locator(".xtab", has_text="已完成").click()
            page.screenshot(path=str(SHOTS / "08-transfers-done.png"))

            # 12. 設定：英文、深色
            page.locator("#nav button[data-page='settings']").click()
            page.locator(".page-settings select").nth(0).select_option("en")
            expect(page.locator("#nav button[data-page='files']")).to_contain_text("Files")
            page.locator(".page-settings select").nth(1).select_option("dark")
            wait_for(lambda: page.evaluate("document.documentElement.dataset.theme") == "dark", what="深色")
            page.locator("#nav button[data-page='files']").click()
            page.screenshot(path=str(SHOTS / "09-dark-en.png"))


if __name__ == "__main__":
    main()
