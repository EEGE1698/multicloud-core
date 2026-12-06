// 同步頁：同步清單（雙向／鏡像／鏡像更新／更新／自訂；本機或雲端）、排程、預覽與同步、上次結果、
// 待處理問題（用按鈕處理）、執行紀錄。

import { el, icon, clear, fmtSize, fmtTime, errText } from './util.js';
import { t } from './i18n.js';
import { modal, confirmDialog, promptDialog, toast } from './dialogs.js';

const STATUS_CHIP = { in_sync: 'ok', done: 'ok', problems: 'warn', halted: 'bad', aborted: 'bad', failed: 'bad' };
const MODES = ['two_way', 'mirror', 'mirror_update', 'update', 'custom'];
const RULE_KEYS = ['only_a', 'only_b', 'a_newer', 'b_newer', 'differ'];
const RULE_ACTS = {
  only_a: ['copy_to_b', 'recycle_a', 'skip'],
  only_b: ['copy_to_a', 'recycle_b', 'skip'],
  a_newer: ['copy_to_b', 'copy_to_a', 'skip'],
  b_newer: ['copy_to_a', 'copy_to_b', 'skip'],
  differ: ['skip', 'copy_to_b', 'copy_to_a'],
};
const DEFAULT_RULES = { only_a: 'copy_to_b', only_b: 'skip', a_newer: 'copy_to_b', b_newer: 'skip', differ: 'skip' };
const SCHED_KINDS = ['manual', 'interval', 'daily', 'weekly', 'monthly', 'once', 'after', 'realtime'];

/** 位置 → 輸入框裡的文字（雲端是「帳號:路徑」）。 */
function placeText(l) {
  if (!l) return '';
  if (l.fs === 'remote') return `${l.remote}:${l.path || ''}`;
  return l.path || '';
}

export class SyncPage {
  constructor(app, root) {
    this.app = app;
    this.root = root;
    this.pairs = [];
    this.selected = null;
    this.resolved = new Map(); // pairId → Set(path)
  }

  setPairs(pairs) {
    this.pairs = pairs;
    if (!this.pairs.some((p) => p.id === this.selected)) this.selected = this.pairs[0]?.id || null;
    for (const p of pairs) {
      const r = this.resolved.get(p.id);
      if (r && p.last && !p.last.problems.some((x) => r.has(x.path))) this.resolved.delete(p.id);
    }
    this.render();
  }

  render() {
    const r = this.root;
    clear(r);
    r.append(el('div', { class: 'page-title' },
      icon('sync', 'lg'), el('span', { text: t('sync.title') }), el('span', { class: 'grow' }),
      el('button', { class: 'btn primary', onclick: () => this.editPair(null) }, t('sync.add'))));
    if (!this.pairs.length) {
      r.append(el('div', { class: 'card empty-state' }, t('sync.none')));
      return;
    }
    const cards = el('div', { class: 'cards' });
    for (const p of this.pairs) cards.append(this.card(p));
    r.append(cards);
  }

  card(p) {
    const running = this.app.transfers.activeSyncFor(p);
    const last = p.last;
    const status = running ? 'running' : last?.status;
    const chipCls = running ? 'run' : STATUS_CHIP[last?.status] || '';
    const chip = el('span', { class: `chip ${chipCls}` },
      el('span', { class: `dot ${running ? 'run' : chipCls === 'ok' ? 'ok' : chipCls === 'warn' ? 'warn' : chipCls === 'bad' ? 'bad' : ''}` }),
      status ? t(`sync.status.${status}`) : t('sync.never'));
    const sel = this.selected === p.id;
    const twoWay = (p.mode || 'two_way') === 'two_way';
    const side = (label, text, loc) => el('div', { class: 'p' },
      el('small', { text: label }),
      loc?.fs === 'remote' ? icon('cloud') : null,
      el('span', { text, title: text }));
    const card = el('div', { class: `card${sel ? ' sel' : ''}`, dataset: { pair: p.id } });
    card.append(el('div', { class: 'card-h', onclick: () => { this.selected = p.id; this.render(); } },
      el('div', { class: 'pair-paths' },
        side('A', p.a, p.a_loc),
        el('div', { class: 'mid', title: t(`sync.mode.${p.mode || 'two_way'}`) }, icon(twoWay ? 'swap' : 'fwd', 'lg')),
        side('B', p.b, p.b_loc)),
      chip));
    const pend = this.resolved.get(p.id)?.size || 0;
    const sched = p.schedule?.kind && p.schedule.kind !== 'manual';
    card.append(el('div', { class: 'pair-meta' },
      el('span', { class: 'chip', dataset: { mode: p.mode || 'two_way' }, text: t(`sync.mode.${p.mode || 'two_way'}`) }),
      el('span', { class: `chip${sched && !p.paused ? ' run' : ''}`, dataset: { schedule: p.schedule?.kind || 'manual' } },
        icon('clock'), ` ${this.schedText(p)}`),
      sched && p.paused ? el('span', { class: 'chip warn', text: t('sched.paused') }) : null,
      sched && !p.paused && p.next_run ? el('span', { class: 'note', text: t('sched.next', { when: fmtTime(p.next_run) }) }) : null));
    card.append(el('div', { class: 'card-acts' },
      el('button', { class: 'btn', disabled: running, onclick: () => this.run(p, false) }, t('sync.preview')),
      el('button', { class: 'btn primary', disabled: running, onclick: () => this.run(p, true) }, t('sync.run')),
      el('button', { class: 'btn', onclick: () => this.editPair(p) }, t('sync.edit')),
      el('button', { class: 'btn', onclick: () => this.showLog(p) }, t('sync.log')),
      sched ? el('button', { class: 'btn', onclick: () => this.setPaused(p, !p.paused) }, t(p.paused ? 'sched.resume' : 'sched.pause')) : null,
      el('button', { class: 'btn', onclick: () => this.openPanes(p, '') }, t('sync.openPanes')),
      el('button', { class: 'btn', onclick: () => this.remove(p) }, t('sync.remove')),
      pend ? el('span', { class: 'chip warn', text: t('sync.resolvedPending', { n: pend }) }) : null,
      el('span', { class: 'note', text: last ? t('sync.lastRun', { what: last.applied ? t('sync.lastApply') : t('sync.lastPreview'), when: fmtTime(last.at) }) : t('sync.never') })));
    if (sel && last) card.append(this.body(p, last));
    return card;
  }

  schedText(p) {
    const s = p.schedule || { kind: 'manual' };
    if (s.kind === 'after') {
      const other = this.pairs.find((x) => x.id === s.pair);
      return t('sched.afterText', { name: other ? `${other.a} → ${other.b}` : '?' });
    }
    if (s.kind === 'interval') return s.minutes % 60 === 0 ? t('sched.everyHours', { n: s.minutes / 60 }) : t('sched.everyMinutes', { n: s.minutes });
    if (s.kind === 'daily') return t('sched.dailyAt', { at: s.at });
    if (s.kind === 'weekly') {
      const names = [...new Set(s.days)].sort().map((d) => t(`wd.${d}`)).join(t('list.sep'));
      return t('sched.weeklyAt', { days: names, at: s.at });
    }
    if (s.kind === 'monthly') return t('sched.monthlyAt', { day: s.day, at: s.at });
    if (s.kind === 'once') return t('sched.onceAt', { date: s.date, at: s.at });
    return t(`sched.${s.kind}`);
  }

  body(p, s) {
    const b = el('div', { class: 'card-body' });
    if (s.status === 'aborted' || (s.status === 'failed' && s.message)) {
      b.append(el('div', { class: 'halted' }, el('b', { text: t(`sync.status.${s.status}`) }), s.message || ''));
      return b;
    }
    if (s.status === 'halted') {
      const box = el('div', { class: 'halted' }, el('b', { text: t('sync.haltedTitle') }));
      const key = { vanish: 'sync.haltedVanish', all_changed: 'sync.haltedAll', empty_source: 'sync.haltedEmpty', mass_recycle: 'sync.haltedMass' };
      for (const h of s.halted) box.append(el('div', { text: t(key[h.kind] || 'sync.haltedAll', { side: h.side, other: h.side === 'A' ? 'B' : 'A', n: h.n, of: h.of }) }));
      box.append(el('p', { text: t('sync.haltedHelp') }), el('button', { class: 'btn primary', onclick: () => this.run(p, true, true) }, t('sync.approve')));
      b.append(box);
      if (s.groups.length) b.append(this.groups(s, false));
      return b;
    }
    const nothing = !s.groups.length && !s.records_only && !s.problems.length;
    if (nothing) b.append(el('p', { text: t('sync.nothing') }));
    if (s.groups.length) b.append(this.groups(s, s.applied));
    if (s.records_only) b.append(el('p', { class: 'note', text: t('sync.recordsOnly', { n: s.records_only }) }));
    if (s.problems.length) {
      b.append(el('div', { class: 'sec-h' }, icon('warn'), el('span', { text: `${t('sync.problems')}：${s.problems.length}` })));
      const done = this.resolved.get(p.id) || new Set();
      const byCode = {};
      for (const pr of s.problems) (byCode[pr.code] ||= []).push(pr);
      for (const pr of s.problems) b.append(this.problemRow(p, pr, done.has(pr.path), byCode[pr.code]));
    }
    if (s.failures.length) {
      b.append(el('div', { class: 'sec-h', text: `${t('sync.failures')}：${s.failures.length}` }));
      b.append(el('div', { class: 'xerrs' }, ...s.failures.map((f) => el('div', {}, el('code', { text: f.path }), ` — ${f.message}`))));
    }
    if (s.skipped) b.append(el('p', { class: 'note', text: t('sync.skipped', { n: s.skipped }) }));
    if (s.held_back) b.append(el('p', { class: 'note', text: t('sync.heldBack', { n: s.held_back }) }));
    for (const x of s.recovered || []) b.append(el('p', { class: 'note', text: t('sync.recovered', { x }) }));
    if (s.warnings.length) b.append(el('details', { class: 'group' }, el('summary', {}, icon('chev'), el('span', { class: 'grow', text: t('sync.warnings') }), el('span', { class: 'count', text: String(s.warnings.length) })), el('ul', {}, ...s.warnings.map((w) => el('li', { text: w })))));
    if (s.leftovers.length) b.append(el('details', { class: 'group' }, el('summary', {}, icon('chev'), el('span', { class: 'grow', text: t('sync.leftovers') }), el('span', { class: 'count', text: String(s.leftovers.length) })), el('ul', {}, ...s.leftovers.map((w) => el('li', { text: w })))));
    if (s.applied && s.groups.some((g) => !g.code.startsWith('kept_'))) b.append(el('p', { class: 'note', text: t('sync.recycleNote') }));
    return b;
  }

  groups(s, applied) {
    const wrap = el('div', {});
    const act = s.groups.filter((g) => !g.code.startsWith('kept_'));
    const kept = s.groups.filter((g) => g.code.startsWith('kept_'));
    const one = (g) => {
      const ul = el('ul', {}, ...g.paths.map((x) => el('li', { text: x })));
      if (g.count > g.paths.length) ul.append(el('li', { text: t('sync.more', { n: g.count - g.paths.length }) }));
      return el('details', { class: 'group', dataset: { code: g.code } }, el('summary', {}, icon('chev'), el('span', { class: 'grow', text: g.label }), el('span', { class: 'count', text: String(g.count) })), ul);
    };
    if (act.length) wrap.append(el('div', { class: 'sec-h', text: applied ? t('sync.did') : t('sync.willDo') }), ...act.map(one));
    if (kept.length) wrap.append(el('div', { class: 'sec-h', text: t('sync.kept') }), ...kept.map(one));
    return wrap;
  }

  problemRow(p, pr, done, sameCode) {
    const ver = (side, st) => el('div', { class: 'ver' },
      el('b', { text: t('sync.side', { side }) }),
      st ? el('span', { text: `${fmtSize(st.size)} · ${fmtTime(st.mtime)}` }) : el('span', { text: t('sync.missing') }));
    const acts = el('div', { class: 'acts' });
    const btn = (label, fn, primary = false) => el('button', { class: `btn${primary ? ' primary' : ''}`, disabled: done, onclick: fn }, label);
    const content = ['both_changed', 'no_baseline_differ', 'hash_uncertain'].includes(pr.code);
    if (content) {
      acts.append(
        btn(t('sync.keepA'), () => this.resolve(p, pr, 'keep_a')),
        btn(t('sync.keepB'), () => this.resolve(p, pr, 'keep_b')),
        btn(t('sync.keepBoth'), () => this.resolve(p, pr, 'keep_both'), true));
      if (sameCode.length > 1) {
        acts.append(el('button', {
          class: 'btn', disabled: done,
          onclick: async () => {
            const choice = await this.pickChoice();
            if (choice) for (const x of sameCode) await this.resolve(p, x, choice, { quiet: true });
          },
        }, `${t('sync.applySame')}（${sameCode.length}）`));
      }
    } else if (pr.code === 'bad_local_name') {
      acts.append(btn(t('sync.renameB'), () => this.renameSide(p, pr, 'b')));
    } else if (pr.code === 'name_collision') {
      acts.append(btn(t('sync.renameA'), () => this.renameSide(p, pr, 'a')), btn(t('sync.renameB'), () => this.renameSide(p, pr, 'b')));
    }
    acts.append(el('button', { class: 'btn', onclick: () => this.openPanes(p, pr.path) }, t('sync.openPanes')));
    return el('div', { class: `prob${done ? ' done' : ''}`, dataset: { path: pr.path } },
      el('div', {}, el('div', { class: 'path', text: pr.path }), el('div', { class: 'why', text: pr.reason })),
      ver('A', pr.a), ver('B', pr.b), acts);
  }

  pickChoice() {
    return modal((close) => el('div', {},
      el('div', { class: 'dlg-h', text: t('sync.applySame') }),
      el('div', { class: 'dlg-f' },
        el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.cancel') }),
        el('button', { class: 'btn', onclick: () => close('keep_a'), text: t('sync.keepA') }),
        el('button', { class: 'btn', onclick: () => close('keep_b'), text: t('sync.keepB') }),
        el('button', { class: 'btn primary', onclick: () => close('keep_both'), text: t('sync.keepBoth') }))));
  }

  markResolved(p, path) {
    if (!this.resolved.has(p.id)) this.resolved.set(p.id, new Set());
    this.resolved.get(p.id).add(path);
  }

  async resolve(p, pr, choice, { quiet = false } = {}) {
    const expect = choice === 'keep_a' ? pr.b : choice === 'keep_b' ? pr.a : pr.b;
    try {
      await this.app.api('pair_resolve', { id: p.id, path: pr.path, choice, expect });
      this.markResolved(p, pr.path);
      if (!quiet) toast(t('sync.resolved', { what: pr.path }), 'ok');
      this.render();
    } catch (e) { /* 已經提示 */ }
  }

  async renameSide(p, pr, side) {
    const old = pr.path.split('/').pop();
    const name = await promptDialog({ title: side === 'a' ? t('sync.renameA') : t('sync.renameB'), label: pr.path, value: old, selectStem: true });
    if (!name || name === old) return;
    try {
      await this.app.api('pair_resolve', { id: p.id, path: pr.path, choice: `rename_${side}`, new_name: name, expect: side === 'a' ? pr.a : pr.b });
      this.markResolved(p, pr.path);
      this.render();
    } catch (e) { /* 已經提示 */ }
  }

  async run(p, apply, approve = false) {
    try {
      await this.app.api('pair_run', { id: p.id, apply, approve });
      this.selected = p.id;
      if (apply) this.resolved.delete(p.id);
      this.render();
    } catch (e) { /* 已經提示 */ }
  }

  async setPaused(p, paused) {
    try { await this.app.api('pair_update', { id: p.id, paused }); } catch (e) { /* 已經提示 */ }
  }

  async remove(p) {
    const ok = await confirmDialog({ title: t('sync.remove'), body: t('sync.removeConfirm') });
    if (!ok) return;
    try { await this.app.api('pair_remove', { id: p.id }); } catch (e) { /* 已經提示 */ }
  }

  openPanes(p, rel) {
    const parentRel = rel.includes('/') ? rel.slice(0, rel.lastIndexOf('/')) : '';
    const at = (loc) => {
      if (!parentRel) return loc;
      if (loc.fs === 'remote') return { ...loc, path: loc.path ? `${loc.path}/${parentRel}` : parentRel };
      const sep = this.app.sep;
      return { fs: 'local', path: loc.path.replace(/[\\/]$/, '') + sep + parentRel.split('/').join(sep) };
    };
    this.app.showPage('files');
    this.app.panes.left.navigate(at(p.a_loc || { fs: 'local', path: p.a }));
    this.app.panes.right.navigate(at(p.b_loc || { fs: 'local', path: p.b }));
  }

  async showLog(p) {
    let entries = [];
    try { entries = (await this.app.api('pair_log', { id: p.id, limit: 200 })).entries; } catch (e) { return; }
    await modal((close) => {
      const list = el('div', { class: 'log-list' });
      if (!entries.length) list.append(el('p', { class: 'note', text: t('sync.logEmpty') }));
      for (const e of entries) {
        const cls = STATUS_CHIP[e.status] || '';
        const counts = (e.groups || []).filter((g) => !g.code.startsWith('kept_')).map((g) => `${g.label} ${g.count}`).join('；');
        const row = el('div', { class: 'log-row', dataset: { trigger: e.trigger } },
          el('span', { class: 'log-time', text: fmtTime(e.at) }),
          el('span', { class: 'chip', text: t(`trigger.${e.trigger}`) }),
          e.preview ? el('span', { class: 'chip', text: t('sync.lastPreview') }) : null,
          el('span', { class: `chip ${cls}`, text: t(`sync.status.${e.status}`) }),
          el('span', { class: 'log-sum', text: [counts, e.problems ? t('log.problems', { n: e.problems }) : '', e.failures ? t('log.failures', { n: e.failures }) : '', e.message || ''].filter(Boolean).join('　') || t('sync.nothing') }));
        list.append(row);
        if (e.failed?.length) list.append(el('div', { class: 'xerrs' }, ...e.failed.map((f) => el('div', {}, el('code', { text: f.path }), ` — ${f.message}`))));
      }
      return el('div', {},
        el('div', { class: 'dlg-h', text: t('sync.logTitle', { name: `${p.a} ${p.mode === 'two_way' ? '⇄' : '→'} ${p.b}` }) }),
        el('div', { class: 'dlg-b' }, list),
        el('div', { class: 'dlg-f' }, el('button', { class: 'btn primary', onclick: () => close(null), text: t('dlg.close') })));
    }, { wide: true });
  }

  /** 新增（`p`＝null）或修改一組同步。 */
  async editPair(p) {
    const editing = !!p;
    const left = this.app.panes.left.loc;
    const right = this.app.panes.right.loc;
    const usable = (l) => (l.fs === 'remote' || (l.fs === 'local' && l.path) ? placeText(l) : '');
    const ia = el('input', { type: 'text', value: editing ? placeText(p.a_loc) : usable(left), spellcheck: 'false', dataset: { key: 'a' }, disabled: editing });
    const ib = el('input', { type: 'text', value: editing ? placeText(p.b_loc) : usable(right), spellcheck: 'false', dataset: { key: 'b' }, disabled: editing });
    const ex = el('textarea', { spellcheck: 'false', dataset: { key: 'excludes' } });
    ex.value = editing ? (p.excludes || []).join('\n') : '';
    // 模式
    let mode = editing ? p.mode || 'two_way' : 'two_way';
    const modeSel = el('select', { dataset: { key: 'mode' } }, ...MODES.map((m) => el('option', { value: m, text: t(`sync.mode.${m}`), selected: m === mode })));
    const modeHelp = el('p', { class: 'note mode-help' });
    const rules = { ...DEFAULT_RULES, ...(p?.rules || {}) };
    const rulesBox = el('div', { class: 'rules-grid' });
    for (const k of RULE_KEYS) {
      const sel = el('select', { dataset: { rule: k }, onchange: (e) => { rules[k] = e.target.value; } },
        ...RULE_ACTS[k].map((a) => el('option', { value: a, text: t(`act.${a}`), selected: rules[k] === a })));
      rulesBox.append(el('span', { text: t(`rule.${k}`) }), sel);
    }
    const showMode = () => {
      modeHelp.textContent = t(`sync.modeHelp.${mode}`);
      rulesBox.style.display = mode === 'custom' ? '' : 'none';
    };
    modeSel.addEventListener('change', () => { mode = modeSel.value; showMode(); });
    // 排程
    const sc = p?.schedule || { kind: 'manual' };
    const kindSel = el('select', { dataset: { key: 'schedule' } }, ...SCHED_KINDS.map((k) => el('option', { value: k, text: t(`sched.${k}`), selected: sc.kind === k })));
    const minutes = el('input', { type: 'number', min: '5', step: '5', value: String(sc.minutes || 60), dataset: { key: 'minutes' } });
    const at = el('input', { type: 'time', value: sc.at || '02:00', dataset: { key: 'at' } });
    const days = new Set(sc.days || [0, 1, 2, 3, 4]);
    const dayBox = el('div', { class: 'days' }, ...[0, 1, 2, 3, 4, 5, 6].map((d) => {
      const cb = el('input', { type: 'checkbox', checked: days.has(d), dataset: { day: String(d) }, onchange: (e) => { if (e.target.checked) days.add(d); else days.delete(d); } });
      return el('label', { class: 'day' }, cb, el('span', { text: t(`wd.${d}`) }));
    }));
    const monthDay = el('input', { type: 'number', min: '1', max: '31', step: '1', value: String(sc.day || 1), dataset: { key: 'day' } });
    const tomorrow = new Date(Date.now() + 86400000);
    const ymd = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
    const onceDate = el('input', { type: 'date', value: sc.date || ymd(tomorrow), dataset: { key: 'date' } });
    const others = this.pairs.filter((x) => !p || x.id !== p.id);
    const afterSel = el('select', { dataset: { key: 'after' } }, ...others.map((x) => el('option', { value: x.id, text: `${x.a} → ${x.b}`, selected: sc.pair === x.id })));
    const catchUp = el('input', { type: 'checkbox', checked: p ? p.catch_up !== false : true, dataset: { key: 'catch_up' } });
    const schedRows = {
      interval: el('label', { class: 'field inline' }, el('span', { text: t('sched.everyLabel') }), minutes, el('span', { text: t('sched.minutesUnit') })),
      daily: el('label', { class: 'field inline' }, el('span', { text: t('sched.atLabel') }), at),
      weekly: el('div', {}, dayBox),
      after: el('label', { class: 'field inline' }, el('span', { text: t('sched.afterLabel') }), afterSel),
      monthly: el('label', { class: 'field inline' }, el('span', { text: t('sched.monthDayLabel') }), monthDay, el('span', { text: t('sched.monthDayUnit') })),
      once: el('label', { class: 'field inline' }, el('span', { text: t('sched.dateLabel') }), onceDate),
    };
    const schedHelp = el('p', { class: 'note' });
    const catchRow = el('label', { class: 'check' }, catchUp, el('span', { text: t('sched.catchUp') }));
    const schedBox = el('div', { class: 'sched-box' });
    const showSched = () => {
      const k = kindSel.value;
      clear(schedBox);
      if (k === 'interval') schedBox.append(schedRows.interval);
      if (k === 'daily') schedBox.append(schedRows.daily);
      if (k === 'weekly') schedBox.append(schedRows.weekly, schedRows.daily);
      if (k === 'monthly') schedBox.append(schedRows.monthly, schedRows.daily);
      if (k === 'once') schedBox.append(schedRows.once, schedRows.daily);
      if (k === 'after') schedBox.append(others.length ? schedRows.after : el('p', { class: 'note', text: t('sched.noOthers') }));
      if (['interval', 'daily', 'weekly', 'monthly', 'once'].includes(k)) schedBox.append(catchRow);
      schedHelp.textContent = t(`sched.help.${k}`);
    };
    kindSel.addEventListener('change', showSched);
    const scheduleValue = () => {
      const k = kindSel.value;
      if (k === 'interval') return { kind: k, minutes: Math.max(5, Math.round(Number(minutes.value) || 60)) };
      if (k === 'daily') return { kind: k, at: at.value || '02:00' };
      if (k === 'weekly') return { kind: k, at: at.value || '02:00', days: [...days].sort() };
      if (k === 'monthly') return { kind: k, at: at.value || '02:00', day: Math.min(31, Math.max(1, Math.round(Number(monthDay.value) || 1))) };
      if (k === 'once') return { kind: k, at: at.value || '02:00', date: onceDate.value };
      if (k === 'after') return { kind: k, pair: afterSel.value || '' };
      return { kind: k };
    };
    const err = el('div', { class: 'note err-text' });
    const result = await modal((close) => {
      const submit = async () => {
        err.textContent = '';
        const payload = {
          mode,
          rules: mode === 'custom' ? rules : undefined,
          excludes: ex.value.split('\n'),
          schedule: scheduleValue(),
          catch_up: catchUp.checked,
        };
        try {
          const rec = editing
            ? await this.app.api('pair_update', { id: p.id, ...payload }, { quiet: true })
            : await this.app.api('pair_add', { a: ia.value.trim(), b: ib.value.trim(), ...payload }, { quiet: true });
          close(rec);
        } catch (e) {
          err.textContent = errText(e);
        }
      };
      return el('div', {},
        el('div', { class: 'dlg-h', text: editing ? t('sync.editTitle') : t('sync.addTitle') }),
        el('div', { class: 'dlg-b' },
          el('label', { class: 'field' }, el('span', { text: t('sync.a') }), el('div', { class: 'row-inline' }, ia, editing ? null : el('button', { class: 'btn', onclick: () => { ia.value = usable(this.app.panes.left.loc); }, text: t('sync.useLeft') }))),
          el('label', { class: 'field' }, el('span', { text: t('sync.b') }), el('div', { class: 'row-inline' }, ib, editing ? null : el('button', { class: 'btn', onclick: () => { ib.value = usable(this.app.panes.right.loc); }, text: t('sync.useRight') }))),
          editing ? null : el('p', { class: 'note', text: t('sync.placeHelp') }),
          el('label', { class: 'field' }, el('span', { text: t('sync.mode') }), modeSel),
          modeHelp,
          rulesBox,
          el('label', { class: 'field' }, el('span', { text: t('sync.excludes') }), ex),
          el('label', { class: 'field' }, el('span', { text: t('sync.schedule') }), kindSel),
          schedBox,
          schedHelp,
          editing ? null : el('p', { class: 'note', text: t('sync.addHelp') }),
          err),
        el('div', { class: 'dlg-f' },
          el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.cancel') }),
          el('button', { class: 'btn primary', onclick: submit, text: editing ? t('sync.save') : t('sync.add') })));
    }, { wide: true, onOpen: () => { showMode(); showSched(); } });
    if (result) {
      this.selected = result.id;
      this.app.showPage('sync');
      toast(`${result.a} ${result.mode === 'two_way' ? '⇄' : '→'} ${result.b}`, 'ok');
    }
  }
}
