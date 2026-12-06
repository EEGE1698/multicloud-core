#!/usr/bin/env python3
"""手工變異測試：對 crate 的複本逐一注入已知錯誤，看測試抓不抓得到。
用法: python3 -I mutate.py <crate_dir> <mutants_module.py> [work_dir]
每個變異體跑 `cargo test --all-targets` 與 `cargo test --doc`（後者只在前者全過時才跑）。
mutants_module 定義 MUTANTS = [dict(id, file, old, new, why)]。
"""
import importlib.util, os, shutil, subprocess, sys, time

crate, modpath = sys.argv[1], sys.argv[2]
work = sys.argv[3] if len(sys.argv) > 3 else crate.rstrip('/') + '-mutwork'

spec = importlib.util.spec_from_file_location('mutants', modpath)
mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod)

if os.path.exists(work):
    shutil.rmtree(work)
shutil.copytree(crate, work, ignore=shutil.ignore_patterns('target'))
env = dict(os.environ, CARGO_NET_OFFLINE='true', CARGO_TARGET_DIR=os.path.join(work, 'target'))

def cargo_test():
    t = time.time()
    try:
        p = subprocess.run(['cargo', 'test', '--quiet', '--all-targets'], cwd=work, env=env,
                           capture_output=True, text=True, timeout=240)
        out = p.stdout + p.stderr
        if p.returncode == 0:
            # --all-targets 不含文件測試（doctest），得另外跑：有些性質只有它鎖得住，
            # 例如「移出證明不能複製」是 compile_fail 的文件測試。
            p = subprocess.run(['cargo', 'test', '--quiet', '--doc'], cwd=work, env=env,
                               capture_output=True, text=True, timeout=240)
            out += p.stdout + p.stderr
        return p.returncode, out, time.time() - t
    except subprocess.TimeoutExpired:
        return 124, 'TIMEOUT', time.time() - t

rc, out, _ = cargo_test()
if rc != 0:
    print('基準測試不過，中止：\n', out[-2000:]); sys.exit(2)

rows = []
for m in mod.MUTANTS:
    path = os.path.join(work, m['file'])
    orig = open(path, encoding='utf-8').read()
    n = orig.count(m['old'])
    if n != 1:
        rows.append((m['id'], 'BAD-PATTERN(%d)' % n, m['why'])); continue
    open(path, 'w', encoding='utf-8').write(orig.replace(m['old'], m['new']))
    rc, out, dt = cargo_test()
    open(path, 'w', encoding='utf-8').write(orig)
    if rc == 0:
        st = 'SURVIVED'
    elif rc == 124:
        st = 'killed(timeout)'
    elif 'could not compile' in out or 'error[E' in out or 'error:' in out and 'test result' not in out:
        st = 'COMPILE-ERROR'
    else:
        st = 'killed'
    rows.append((m['id'], st, m['why']))
    print('%-5s %-14s %s' % (m['id'], st, m['why']), flush=True)

killed = sum(1 for r in rows if r[1].startswith('killed'))
surv = [r for r in rows if r[1] == 'SURVIVED']
bad = [r for r in rows if r[1] not in ('SURVIVED',) and not r[1].startswith('killed')]
print('\n總計 %d 個；抓到 %d；漏掉 %d；無效 %d' % (len(rows), killed, len(surv), len(bad)))
for r in surv: print('  漏掉:', r[0], r[2])
for r in bad: print('  無效:', r[0], r[1], r[2])
