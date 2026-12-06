// 底部的傳輸面板：進行中／已完成／錯誤／待處理問題。遇到要你決定的事就跳出對話框。

import { el, icon, clear, fmtSize, fmtSpeed, fmtDuration } from './util.js';
import { t } from './i18n.js';
import { conflictDialog, toast } from './dialogs.js';

const ACTIVE = new Set(['queued', 'scanning', 'running', 'paused', 'waiting']);
const KIND_ICON = { copy: 'copy', move: 'move', recycle: 'recycle', restore: 'restore', sync: 'sync', preview: 'sync', open: 'download', login: 'cloud', rclone: 'download', download: 'download', tool: 'download' };

function baseName(p) {
  if (!p) return '';
  const parts = p.split(/[\\/]/).filter(Boolean);
  return parts.pop() || p;
}

export class Transfers {
  constructor(app, root) {
    this.app = app;
    this.root = root;
    this.jobs = new Map();
    this.tab = 'active';
    this.collapsed = false;
    this.expanded = new Set();
    this.asking = null;
    this.pending = false;
    this.build();
  }

  build() {
    clear(this.root);
    this.headEl = el('div', { class: 'xfer-head' });
    this.bodyEl = el('div', { class: 'xfer-body' });
    this.root.append(this.headEl, this.bodyEl);
    this.render();
  }

  setAll(list) {
    this.jobs = new Map(list.map((j) => [j.id, j]));
    this.schedule();
  }

  update(views) {
    for (const v of views || []) {
      const prev = this.jobs.get(v.id);
      // 事件可能晚到：比手上舊的版本不要（免得舊的「進行中」蓋掉「完成」）。
      if (prev && prev.rev > v.rev) continue;
      this.jobs.set(v.id, v);
      if (prev && ACTIVE.has(prev.state) && !ACTIVE.has(v.state)) this.onFinished(v);
    }
    this.schedule();
    this.maybeAsk();
  }

  onFinished(v) {
    // 新增帳號、下載 rclone、安裝工具：結果顯示在那個對話框裡；下載中心的任務自己通知。
    if (['login', 'rclone', 'tool', 'download'].includes(v.kind)) return;
    if (v.state === 'failed') {
      toast(`${this.title(v)}：${v.message || t('state.failed')}`, 'bad');
    } else if (v.state === 'done') {
      if (v.error_count) toast(`${this.title(v)}：${t('state.doneWithErrors', { n: v.error_count })}`, 'bad');
      else if (v.kind !== 'sync' && v.kind !== 'preview') toast(t(`done.${v.kind}`) || this.title(v), 'ok');
    }
  }

  async maybeAsk() {
    if (this.asking !== null) return;
    const j = [...this.jobs.values()].find((x) => x.state === 'waiting' && x.question);
    if (!j) return;
    this.asking = j.id;
    try {
      const a = await conflictDialog(j.question);
      await this.app.api('job_answer', { id: j.id, choice: a.choice, apply_all: a.apply_all });
    } catch (e) { /* 工作可能已經被取消 */ }
    // 等後端把狀態推回來，避免同一個問題問兩次。
    setTimeout(() => { this.asking = null; this.maybeAsk(); }, 150);
  }

  schedule() {
    if (this.pending) return;
    this.pending = true;
    requestAnimationFrame(() => { this.pending = false; this.render(); });
  }

  groups() {
    const all = [...this.jobs.values()].sort((a, b) => b.id - a.id);
    return {
      active: all.filter((j) => ACTIVE.has(j.state)).reverse(),
      done: all.filter((j) => (j.state === 'done' && !j.error_count) || j.state === 'cancelled'),
      errors: all.filter((j) => j.state === 'failed' || (j.state === 'done' && j.error_count)),
    };
  }

  title(j) {
    if (j.kind === 'sync' || j.kind === 'preview') {
      const pair = (this.app.pairs || []).find((p) => p.a === j.from && p.b === j.to);
      const arrow = pair && pair.mode && pair.mode !== 'two_way' ? '→' : '⇄';
      return `${t(`job.${j.kind}`)} ${baseName(j.from)} ${arrow} ${baseName(j.to)}`;
    }
    if (j.kind === 'tool') return j.title;
    if (j.kind === 'download') {
      const m = /「(.*)」/.exec(j.title || '');
      return `${t('job.download')}「${m ? m[1] : baseName(j.from)}」`;
    }
    const more = j.items > 1 ? ` ${t('job.more', { n: j.items - 1 })}` : '';
    return `${t(`job.${j.kind}`)}「${baseName(j.from)}」${more}`;
  }

  render() {
    const g = this.groups();
    const problems = this.app.problemCount();
    this.app.setSpeed(g.active.reduce((s, j) => s + (j.state === 'running' ? j.speed || 0 : 0), 0));
    clear(this.headEl);
    const tab = (key, label, n, cls) => el('button', {
      class: `xtab${this.tab === key ? ' active' : ''}`,
      onclick: () => { this.tab = key; this.collapsed = false; this.root.classList.remove('collapsed'); this.render(); },
    }, el('span', { text: label }), el('span', { class: `count ${n ? cls : ''}`, text: String(n) }));
    this.headEl.append(
      tab('active', t('xfer.active'), g.active.length, 'hot'),
      tab('done', t('xfer.done'), g.done.length, ''),
      tab('errors', t('xfer.errors'), g.errors.length, 'bad'),
      tab('problems', t('xfer.problems'), problems, 'bad'),
      el('div', { class: 'tools-grow' }),
      el('button', { class: 'tbtn', onclick: () => this.app.api('jobs_pause_all') }, icon('pause'), el('span', { text: t('xfer.pauseAll') })),
      el('button', { class: 'tbtn', onclick: () => this.app.api('jobs_resume_all') }, icon('play'), el('span', { text: t('xfer.resumeAll') })),
      el('button', { class: 'tbtn', onclick: () => this.app.api('jobs_clear').then(() => this.app.reloadJobs()) }, icon('check'), el('span', { text: t('xfer.clear') })),
      el('button', {
        class: 'ibtn', title: this.collapsed ? t('xfer.expand') : t('xfer.collapse'),
        onclick: () => { this.collapsed = !this.collapsed; this.root.classList.toggle('collapsed', this.collapsed); this.render(); },
      }, icon(this.collapsed ? 'up' : 'chevdown')),
    );
    if (this.collapsed) return;
    clear(this.bodyEl);
    if (this.tab === 'problems') {
      if (!problems) this.bodyEl.append(el('div', { class: 'xempty', text: t('xfer.noProblems') }));
      else this.bodyEl.append(el('div', { class: 'xempty' }, el('button', { class: 'btn primary', onclick: () => this.app.showPage('sync'), text: `${t('xfer.goProblems')}（${problems}）` })));
      return;
    }
    const list = g[this.tab];
    if (!list.length) {
      this.bodyEl.append(el('div', { class: 'xempty', text: t('xfer.none') }));
      return;
    }
    for (const j of list) this.bodyEl.append(this.row(j));
  }

  row(j) {
    const active = ACTIVE.has(j.state);
    let frac = null;
    if (j.bytes_total > 0) frac = j.bytes_done / j.bytes_total;
    else if (j.files_total > 0) frac = j.files_done / j.files_total;
    if (j.state === 'done') frac = 1;
    const indet = active && (frac === null || j.state === 'scanning') && j.state !== 'paused' && j.state !== 'queued';
    const barCls = j.state === 'failed' ? 'bad' : j.state === 'done' ? (j.error_count ? 'bad' : 'ok') : indet ? 'indet' : '';
    const pct = frac === null ? 0 : Math.min(100, Math.round(frac * 1000) / 10);
    const left = [];
    if (j.bytes_total) left.push(`${fmtSize(j.bytes_done)} / ${fmtSize(j.bytes_total)}`);
    if (j.files_total > 1) left.push(t('xfer.files', { done: j.files_done, total: j.files_total }));
    const right = [];
    if (j.state === 'running' && j.speed > 0) {
      right.push(fmtSpeed(j.speed));
      if (j.bytes_total > j.bytes_done) right.push(t('xfer.eta', { t: fmtDuration((j.bytes_total - j.bytes_done) / j.speed) }));
    }
    let stateText = t(`state.${j.state}`);
    if (j.state === 'done' && j.error_count) stateText = t('state.doneWithErrors', { n: j.error_count });
    if (j.state === 'running' && j.message === '驗證中') stateText = t('verifying');
    const acts = el('div', { class: 'xacts' });
    const ab = (ic, label, fn) => el('button', { class: 'ibtn', title: label, onclick: fn }, icon(ic));
    if (['running', 'scanning', 'queued'].includes(j.state)) acts.append(ab('pause', t('xfer.pause'), () => this.control(j.id, 'pause')));
    if (j.state === 'paused') acts.append(ab('play', t('xfer.resume'), () => this.control(j.id, 'resume')));
    if (j.state === 'waiting') acts.append(ab('warn', t('xfer.answer'), () => { this.asking = null; this.maybeAsk(); }));
    if (active) acts.append(ab('x', t('xfer.cancel'), () => this.control(j.id, 'cancel')));
    if ((j.state === 'failed' || j.state === 'cancelled' || j.error_count) && j.retryable) acts.append(ab('refresh', t('xfer.retry'), () => this.app.api('retry', { id: j.id })));
    if (j.error_count || (j.state === 'failed' && j.message)) {
      acts.append(ab('info', t('xfer.details'), () => {
        if (this.expanded.has(j.id)) this.expanded.delete(j.id); else this.expanded.add(j.id);
        this.render();
      }));
    }
    const sub = j.to ? `${j.from || ''} → ${j.to}` : j.from || '';
    const row = el('div', { class: 'xrow', dataset: { job: String(j.id), state: j.state } },
      icon(KIND_ICON[j.kind] || 'file', 'lg'),
      el('div', { class: 'ttl' }, el('b', { text: this.title(j) }), el('small', { text: j.current && active ? j.current : sub, title: sub })),
      el('div', { class: 'prog' },
        el('div', { class: `bar ${barCls}` }, el('i', { style: { width: `${pct}%` } })),
        el('small', {}, el('span', { text: left.join(' · ') }), el('span', { text: right.join(' · ') }))),
      el('span', { class: `state ${j.state}`, text: stateText }),
      acts,
    );
    if (this.expanded.has(j.id)) {
      const box = el('div', { class: 'xerrs' });
      if (j.state === 'failed' && j.message) box.append(el('div', { text: j.message }));
      for (const er of j.errors || []) box.append(el('div', {}, el('code', { text: er.path }), ` — ${er.message}`));
      if (j.error_count > (j.errors || []).length) box.append(el('div', { text: `…+${j.error_count - j.errors.length}` }));
      row.append(box);
    }
    return row;
  }

  async control(id, action) {
    await this.app.api('job_control', { id, action });
  }

  activeSyncFor(pair) {
    return [...this.jobs.values()].some((j) => (j.kind === 'sync' || j.kind === 'preview') && ACTIVE.has(j.state) && j.from === pair.a && j.to === pair.b);
  }
}
