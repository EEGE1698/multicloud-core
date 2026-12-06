"""同步頁介面測試：同步方式（鏡像、更新、自訂）、排程、修改、執行紀錄、雲端目的地，用 Chromium 實際點按。

用法（在工作區根目錄）：
    cargo build -p mcm-app --features devserver --bin mcm-devserver
    python3 mcm-gui/tests/ui_sync.py [截圖資料夾]
"""

import json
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
SHOTS = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(tempfile.mkdtemp(prefix="mcm-sync-shots-"))
SHOTS.mkdir(parents=True, exist_ok=True)


def wait_for(pred, timeout=20.0, what="條件"):
    end = time.time() + timeout
    while time.time() < end:
        if pred():
            return
        time.sleep(0.05)
    raise AssertionError(f"等不到：{what}")


def main():
    tmp = Path(tempfile.mkdtemp(prefix="mcm-sync-ui-"))
    errors = []
    proc = None
    try:
        a = tmp / "data" / "A"
        b = tmp / "data" / "B"
        cloud = tmp / "cloud"
        for d in (a / "sub", b, cloud, tmp / "data" / ".mc-recycle"):
            d.mkdir(parents=True)
        (a / "one.txt").write_text("1")
        (a / "sub" / "two.txt").write_text("2")
        (b / "extra.txt").write_text("extra")
        cfg = tmp / "config"
        (cfg / "rclone").mkdir(parents=True)
        (cfg / "rclone" / "rclone.conf").write_text(f"[cloud]\ntype = alias\nremote = {cloud}\n")
        (cfg / "settings.json").write_text(json.dumps({
            "left": {"fs": "local", "path": str(a)},
            "right": {"fs": "local", "path": str(b)},
            "theme": "light",
        }))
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
            try:
                page.goto(url, timeout=30000)
            except Exception:
                page.goto(url, timeout=30000)
            page.wait_for_selector("body[data-ready='1']", timeout=15000)
            try:
                run(page, a, b, cloud)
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
        if proc:
            proc.terminate()
            proc.wait(timeout=5)
        shutil.rmtree(tmp, ignore_errors=True)
    assert not errors, "\n".join(errors)
    print(f"同步頁介面測試通過；截圖在 {SHOTS}")


def run(page, a, b, cloud):
    page.locator("#nav button[data-page='sync']").click()
    # 1. 新增：鏡像＋每天 03:00
    page.locator(".page-sync .page-title button.primary").click()
    dlg = page.locator(".dialog")
    expect(dlg.locator("input[data-key='a']")).to_have_value(str(a))
    expect(dlg.locator("input[data-key='b']")).to_have_value(str(b))
    dlg.locator("select[data-key='mode']").select_option("mirror")
    expect(dlg.locator(".mode-help")).to_contain_text("B 變得跟 A 一模一樣")
    expect(dlg.locator(".rules-grid")).to_be_hidden()
    dlg.locator("select[data-key='schedule']").select_option("daily")
    dlg.locator("input[data-key='at']").fill("03:00")
    page.screenshot(path=str(SHOTS / "s01-add-mirror.png"))
    dlg.locator(".dlg-f button.primary").click()
    expect(page.locator(".dialog")).to_have_count(0)
    card = page.locator(".page-sync .card[data-pair]").first
    expect(card.locator(".chip[data-mode='mirror']")).to_contain_text("鏡像")
    expect(card.locator(".chip[data-schedule='daily']")).to_contain_text("每天 03:00")
    expect(card).to_contain_text("下一次")

    # 2. 預覽 → 同步
    card.locator(".card-acts button", has_text="預覽").click()
    expect(card.locator("details.group[data-code='a_to_b_new']")).to_contain_text("2")
    expect(card.locator("details.group[data-code='recycle_b']")).to_contain_text("1")
    assert (b / "extra.txt").exists(), "預覽不動檔案"
    card.locator(".card-acts button.primary", has_text="同步").click()
    wait_for(lambda: (b / "one.txt").exists() and (b / "sub" / "two.txt").exists() and not (b / "extra.txt").exists(), what="鏡像完成")
    expect(card.locator(".chip.ok")).to_be_visible()
    page.screenshot(path=str(SHOTS / "s02-mirrored.png"))

    # 3. 修改：改成「自訂」＋每 30 分鐘
    card.locator(".card-acts button", has_text="修改").click()
    dlg = page.locator(".dialog")
    expect(dlg.locator("input[data-key='a']")).to_be_disabled()
    dlg.locator("select[data-key='mode']").select_option("custom")
    expect(dlg.locator(".rules-grid")).to_be_visible()
    dlg.locator("select[data-rule='only_b']").select_option("copy_to_a")
    dlg.locator("select[data-key='schedule']").select_option("interval")
    dlg.locator("input[data-key='minutes']").fill("30")
    page.screenshot(path=str(SHOTS / "s03-edit-custom.png"))
    dlg.locator(".dlg-f button.primary").click()
    expect(page.locator(".dialog")).to_have_count(0)
    expect(card.locator(".chip[data-mode='custom']")).to_be_visible()
    expect(card.locator(".chip[data-schedule='interval']")).to_contain_text("每 30 分鐘")
    # 自訂：B 新增的檔案會複製回 A
    (b / "from-b.txt").write_text("b")
    card.locator(".card-acts button.primary", has_text="同步").click()
    wait_for(lambda: (a / "from-b.txt").exists(), what="自訂規則把 B 的新檔複製到 A")

    # 4. 暫停排程
    card.locator(".card-acts button", has_text="暫停排程").click()
    expect(card.locator(".pair-meta")).to_contain_text("排程暫停中")
    card.locator(".card-acts button", has_text="恢復排程").click()
    expect(card.locator(".pair-meta")).not_to_contain_text("排程暫停中")

    # 5. 執行紀錄
    card.locator(".card-acts button", has_text="執行紀錄").click()
    dlg = page.locator(".dialog")
    expect(dlg.locator(".log-row")).to_have_count(3)
    expect(dlg.locator(".log-row").first).to_contain_text("手動")
    page.screenshot(path=str(SHOTS / "s04-history.png"))
    dlg.locator(".dlg-f button.primary").click()

    # 6. 雲端目的地：A → cloud:備份（鏡像），B 不存在就建
    page.locator(".page-sync .page-title button.primary").click()
    dlg = page.locator(".dialog")
    dlg.locator("input[data-key='b']").fill("cloud:備份/電腦")
    dlg.locator("select[data-key='mode']").select_option("mirror")
    dlg.locator(".dlg-f button.primary").click()
    expect(page.locator(".dialog")).to_have_count(0)
    cc = page.locator(".page-sync .card[data-pair]", has_text="cloud:備份/電腦")
    expect(cc.locator(".pair-paths svg")).to_have_count(2)  # 雲端那一邊有雲朵；中間是箭頭
    cc.locator(".card-acts button.primary", has_text="同步").click()
    wait_for(lambda: (cloud / "備份" / "電腦" / "sub" / "two.txt").exists(), what="鏡像到雲端")
    page.screenshot(path=str(SHOTS / "s05-cloud-pair.png"))

    # 7. 不合法的排程會被擋
    page.locator(".page-sync .page-title button.primary").click()
    dlg = page.locator(".dialog")
    dlg.locator("input[data-key='a']").fill(str(b))
    dlg.locator("input[data-key='b']").fill("cloud:另一個")
    dlg.locator("select[data-key='mode']").select_option("update")
    dlg.locator("select[data-key='schedule']").select_option("weekly")
    for d in range(7):
        box = dlg.locator(f"input[data-day='{d}']")
        if box.is_checked():
            box.uncheck()
    dlg.locator(".dlg-f button.primary").click()
    expect(dlg.locator(".err-text")).to_contain_text("每週至少要選一天")
    dlg.locator(".dlg-f button", has_text="取消").click()


if __name__ == "__main__":
    main()
