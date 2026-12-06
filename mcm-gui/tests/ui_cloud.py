"""雲端介面測試：mcm-devserver＋真的 rclone（PATH 上要有），用 Chromium 實際點按。

用法（在工作區根目錄）：
    cargo build -p mcm-app --features devserver --bin mcm-devserver
    python3 mcm-gui/tests/ui_cloud.py [截圖資料夾]

「雲端帳號」用 rclone 的 alias（內容其實在測試資料夾裡，方便核對）。檢查：
側欄帳號、雲端窗格、上傳、雲端新資料夾／改名／回收／還原、從雲端拖回本機、新增帳號對話框（真的建立帳號）、
移除帳號（檔案不動）；以及沒有 rclone 時「下載 rclone」的流程（用本機假的下載站）。
"""

import hashlib
import http.server
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from pathlib import Path

from playwright.sync_api import sync_playwright, expect

ROOT = Path(__file__).resolve().parents[2]
SERVER = ROOT / "target" / "debug" / "mcm-devserver"
UI = ROOT / "mcm-gui" / "ui"
SHOTS = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(tempfile.mkdtemp(prefix="mcm-cloud-shots-"))
SHOTS.mkdir(parents=True, exist_ok=True)


def pick(pane, name):
    f = pane.locator(".filter")
    f.fill(name)
    pane.locator(".row", has_text=name).first.click()
    f.fill("")
    pane.locator(".list").focus()


def wait_for(pred, timeout=20.0, what="條件"):
    end = time.time() + timeout
    while time.time() < end:
        if pred():
            return
        time.sleep(0.05)
    raise AssertionError(f"等不到：{what}")


def start_server(cfg, state, extra=()):
    proc = subprocess.Popen(
        [str(SERVER), "--ui", str(UI), "--port", "0", "--config", str(cfg), "--state", str(state), *extra],
        stdout=subprocess.PIPE, text=True,
    )
    url = proc.stdout.readline().strip()
    assert url.startswith("http://127.0.0.1:"), url
    return proc, url


def open_page(browser, url, errors):
    page = browser.new_page(viewport={"width": 1440, "height": 900}, device_scale_factor=1)
    page.on("console", lambda m: errors.append(f"console.{m.type}: {m.text}") if m.type == "error" else None)
    page.on("pageerror", lambda e: errors.append(f"pageerror: {e}"))
    try:
        page.goto(url, timeout=20000)
    except Exception:
        print("（第一次載入逾時，重試）")
        page.goto(url, timeout=30000)
    page.wait_for_selector("body[data-ready='1']", timeout=15000)
    return page


def fake_rclone_site(dirpath, ver):
    """假的 rclone 官方站：version.txt、SHA256SUMS、zip（裡面是一個會印版本號的小腳本）。"""
    suffix = "linux-amd64"
    script = f"#!/bin/sh\necho 'rclone {ver}'\n".encode()
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr(f"rclone-{ver}-{suffix}/rclone", script)
    data = buf.getvalue()
    (dirpath / ver).mkdir(parents=True)
    (dirpath / "version.txt").write_text(f"rclone {ver}\n")
    name = f"rclone-{ver}-{suffix}.zip"
    (dirpath / ver / name).write_bytes(data)
    (dirpath / ver / "SHA256SUMS").write_text(f"{hashlib.sha256(data).hexdigest()}  {name}\n")

    class H(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *a, **k):
            super().__init__(*a, directory=str(dirpath), **k)

        def log_message(self, *a):
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


def main():
    if shutil.which("rclone") is None:
        print("沒有 rclone，跳過雲端介面測試")
        return
    tmp = Path(tempfile.mkdtemp(prefix="mcm-cloud-ui-"))
    errors = []
    procs = []
    try:
        local = tmp / "data" / "L"
        cloud = tmp / "cloud"
        second = tmp / "second"
        for d in (local / "相簿", cloud, second, tmp / "data" / ".mc-recycle"):
            d.mkdir(parents=True)
        (local / "上傳我.txt").write_text("upload me")
        (local / "相簿" / "a.jpg").write_bytes(os.urandom(4000))
        (second / "在第二個帳號.txt").write_text("second")
        cfg = tmp / "config"
        (cfg / "rclone").mkdir(parents=True)
        (cfg / "rclone" / "rclone.conf").write_text(f"[cloud]\ntype = alias\nremote = {cloud}\n")
        (cfg / "settings.json").write_text(json.dumps({
            "left": {"fs": "local", "path": str(local)},
            "right": {"fs": "remote", "remote": "cloud", "path": ""},
            "theme": "light",
        }))
        proc, url = start_server(cfg, tmp / "state")
        procs.append(proc)

        # 沒有 rclone 的情況（另一個設定資料夾；不從 PATH 找；假的下載站）
        site_dir = tmp / "site"
        site_dir.mkdir()
        site, base = fake_rclone_site(site_dir, "v9.9.9")
        cfg2 = tmp / "config2"
        cfg2.mkdir()
        proc2, url2 = start_server(cfg2, tmp / "state2", ["--no-rclone-path", "--rclone-download-base", base])
        procs.append(proc2)

        with sync_playwright() as p:
            browser = p.chromium.launch()
            page = open_page(browser, url, errors)
            try:
                run_cloud(page, local, cloud, second)
                page2 = open_page(browser, url2, errors)
                run_no_rclone(page2, cfg2)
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
        site.shutdown()
    finally:
        for pr in procs:
            pr.terminate()
            pr.wait(timeout=5)
        shutil.rmtree(tmp, ignore_errors=True)
    assert not errors, "\n".join(errors)
    print(f"雲端介面測試通過；截圖在 {SHOTS}")


def run_cloud(page, local, cloud, second):
    left = page.locator("#pane-left")
    right = page.locator("#pane-right")
    side = page.locator("#sidebar")
    expect(side.locator(".side-item[data-account='cloud']")).to_be_visible()
    expect(right.locator(".crumb", has_text="cloud")).to_be_visible()
    expect(right.locator(".list-empty")).to_be_visible()
    page.screenshot(path=str(SHOTS / "c01-cloud-pane.png"))

    # 1. 上傳：檔案＋資料夾
    pick(left, "上傳我.txt")
    left.locator(".row", has_text="相簿").click(modifiers=["Control"])
    left.locator("button.tbtn[title='複製到另一邊']").click()
    wait_for(lambda: (cloud / "上傳我.txt").exists() and (cloud / "相簿" / "a.jpg").exists(), what="上傳到雲端")
    assert (cloud / "相簿" / "a.jpg").read_bytes() == (local / "相簿" / "a.jpg").read_bytes()
    expect(right.locator(".row", has_text="上傳我.txt")).to_be_visible()

    # 2. 雲端新資料夾
    right.locator(".list").click(position={"x": 200, "y": 300})
    right.locator("button.tbtn[title='新資料夾']").click()
    inp = page.locator(".dialog input")
    inp.fill("雲端資料夾")
    inp.press("Enter")
    wait_for(lambda: (cloud / "雲端資料夾").is_dir(), what="雲端新資料夾")

    # 3. F2 改名
    pick(right, "上傳我.txt")
    page.keyboard.press("F2")
    inp = page.locator(".dialog input")
    inp.fill("改過名.txt")
    inp.press("Enter")
    wait_for(lambda: (cloud / "改過名.txt").exists() and not (cloud / "上傳我.txt").exists(), what="雲端改名")

    # 4. 右鍵選單有「取得分享連結」，沒有「在檔案總管中顯示」
    right.locator(".row", has_text="改過名.txt").click(button="right")
    menu = page.locator("#menu")
    expect(menu).to_contain_text("取得分享連結")
    expect(menu).not_to_contain_text("在檔案總管中顯示")
    page.keyboard.press("Escape")

    # 5. Delete → 雲端回收區
    pick(right, "改過名.txt")
    page.keyboard.press("Delete")
    page.locator(".dialog button.primary").click()
    wait_for(lambda: not (cloud / "改過名.txt").exists(), what="雲端回收")
    rec = list((cloud / ".mc-recycle").rglob("改過名.txt"))
    assert len(rec) == 1, rec
    stamp = rec[0].parent.name

    # 6. 用路徑列進雲端回收區、還原
    right.locator(".list").focus()
    page.keyboard.press("Control+l")
    pinp = right.locator(".path-input")
    pinp.fill(f"cloud:.mc-recycle/{stamp}")
    pinp.press("Enter")
    expect(right.locator(".banner")).to_contain_text("回收區")
    pick(right, "改過名.txt")
    right.locator("button.tbtn", has_text="還原").click()
    wait_for(lambda: (cloud / "改過名.txt").exists(), what="雲端還原")
    page.screenshot(path=str(SHOTS / "c02-cloud-recycle.png"))

    # 7. 從雲端拖回本機（複製）
    right.locator(".crumb", has_text="cloud").click()
    expect(right.locator(".row", has_text="改過名.txt")).to_be_visible()
    right.locator(".filter").fill("改過名")
    right.locator(".row", has_text="改過名.txt").drag_to(left.locator(".list"))
    right.locator(".filter").fill("")
    wait_for(lambda: (local / "改過名.txt").exists(), what="從雲端拖回本機")
    assert (local / "改過名.txt").read_text() == "upload me"
    assert not any(n.name.startswith(".mcm-partial-") for n in local.iterdir())

    # 8. 新增帳號對話框：其他（rclone 類型）→ alias
    page.locator("#nav button[data-page='add-account']").click()
    dlg = page.locator(".dialog")
    expect(dlg).to_contain_text("已找到 rclone")
    expect(dlg.locator(".svc-card[data-service='gdrive']")).to_be_enabled()
    page.screenshot(path=str(SHOTS / "c03-add-account.png"))
    dlg.locator(".svc-card[data-service='other']").click()
    dlg.locator("input[data-key='__name']").fill("Second")
    dlg.locator("input[data-key='type']").fill("alias")
    dlg.locator("textarea[data-key='params']").fill(f"remote = {second}")
    dlg.locator("button.primary").click()
    expect(page.locator(".dialog")).to_have_count(0, timeout=20000)
    expect(side.locator(".side-item[data-account='Second']")).to_be_visible()
    active = page.locator(".pane.active")
    expect(active.locator(".row", has_text="在第二個帳號.txt")).to_be_visible(timeout=15000)
    page.screenshot(path=str(SHOTS / "c04-account-added.png"))

    # 9. 移除帳號：檔案不動
    side.locator(".side-item[data-account='Second']").click(button="right")
    page.locator("#menu .mi", has_text="移除帳號").click()
    expect(page.locator(".dialog")).to_contain_text("雲端上的檔案完全不動")
    page.locator(".dialog button.primary").click()
    expect(side.locator(".side-item[data-account='Second']")).to_have_count(0)
    assert (second / "在第二個帳號.txt").read_text() == "second"

    # 10. 設定頁有雲端區塊
    page.locator("#nav button[data-page='settings']").click()
    expect(page.locator(".page-settings")).to_contain_text("一個工作同時傳幾個檔案")
    lim = page.locator(".page-settings input[data-key='limit_down_mbps']")
    lim.fill("2.5")
    lim.press("Tab")
    wait_for(lambda: page.evaluate("window.__mcm.settings.limit_down_mbps") == 2.5, what="限速設定")
    page.locator("#nav button[data-page='files']").click()


def run_no_rclone(page, cfg2):
    page.locator("#nav button[data-page='add-account']").click()
    dlg = page.locator(".dialog")
    expect(dlg).to_contain_text("雲端功能要用 rclone")
    expect(dlg.locator(".svc-card[data-service='gdrive']")).to_be_disabled()
    page.screenshot(path=str(SHOTS / "c05-no-rclone.png"))
    dlg.locator("button", has_text="下載 rclone").click()
    expect(dlg).to_contain_text("已找到 rclone v9.9.9", timeout=20000)
    expect(dlg.locator(".svc-card[data-service='gdrive']")).to_be_enabled()
    assert (cfg2 / "rclone" / "rclone").exists()
    page.screenshot(path=str(SHOTS / "c06-rclone-installed.png"))
    dlg.locator("button", has_text="關閉").click()


if __name__ == "__main__":
    main()
