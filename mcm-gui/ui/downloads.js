// 下載中心：擺渡任務清單（模仿 PikPak 的離線下載）、新增下載（貼連結 → 預覽分類與路線 → 密碼、目的地、影音選項）、
// 書籤匯入（乾跑預覽、勾選）、工具（yt-dlp、FFmpeg、Deno、BaiduPCS-Go）、百度登入。

import { call, on, off } from './api.js';
import { el, icon, clear, fmtSize, fmtSpeed, fmtTime, fmtDuration, errText, debounce } from './util.js';
import { t } from './i18n.js';
import { modal, confirmDialog, toast } from './dialogs.js';

const ACTIVE_JOB = new Set(['queued', 'scanning', 'running', 'paused', 'waiting']);
const KIND_ICON = {
  direct: 'download', video: 'video', magnet: 'link', torrent: 'link', baidu_share: 'cloud', pikpak_share: 'cloud',
  short_link: 'link', gdrive: 'cloud', onedrive: 'cloud', page: 'doc',
};
const HEIGHTS = [2160, 1440, 1080, 720, 480, 360];
const MEDIA_MODES = ['video', 'audio_m4a', 'audio_mp3'];

function placeText(l) {
  if (!l) return '';
  if (l.fs === 'remote') return `${l.remote}:${l.path || ''}`;
  return l.path || '';
}

/** 等一個背景工作結束。 */
function watchJob(id, onView = () => {}) {
  return new Promise((resolve) => {
    const handler = (payload) => {
      for (const v of payload.jobs || []) {
        if (v.id !== id) continue;
        onView(v);
        if (['done', 'failed', 'cancelled'].includes(v.state)) {
          off('jobs', handler);
          resolve(v);
        }
      }
    };
    on('jobs', handler);
    call('jobs').then((r) => handler({ jobs: r.jobs })).catch(() => {});
  });
}

export class DownloadsPage {
  constructor(app, root) {
    this.app = app;
    this.root = root;
    this.tasks = new Map();
    this.defaults = { dest: '', media: { mode: 'video', max_height: 1080, playlist: false } };
    this.filter = 'active';
    this.loaded = false;
    this.pending = false;
    on('downloads', (p) => this.onEvent(p));
  }

  async load() {
    try {
      const r = await this.app.api('dl_list', {}, { quiet: true });
      this.tasks = new Map(r.tasks.map((x) => [x.id, x]));
      this.defaults = r.defaults;
      this.loaded = true;
    } catch (e) { /* 下次再試 */ }
    this.schedule();
  }

  onEvent(p) {
    for (const x of p.tasks || []) this.tasks.set(x.id, x);
    for (const id of p.removed || []) this.tasks.delete(id);
    this.schedule();
  }

  /** 進度（傳輸面板的工作）變了。 */
  onJobs() {
    if (this.app.page === 'downloads') this.schedule();
  }

  schedule() {
    if (this.pending) return;
    this.pending = true;
    requestAnimationFrame(() => {
      this.pending = false;
      this.app.renderNav?.();
      if (this.app.page === 'downloads') this.render();
    });
  }

  activeCount() {
    return [...this.tasks.values()].filter((x) => !['done', 'failed', 'cancelled'].includes(x.stage)).length;
  }

  groups() {
    const all = [...this.tasks.values()].sort((a, b) => b.created - a.created || (b.id > a.id ? 1 : -1));
    return {
      active: all.filter((x) => !['done', 'failed', 'cancelled'].includes(x.stage)).reverse(),
      done: all.filter((x) => x.stage === 'done'),
      failed: all.filter((x) => x.stage === 'failed' || x.stage === 'cancelled'),
    };
  }

  render() {
    const r = this.root;
    clear(r);
    const g = this.groups();
    r.append(el('div', { class: 'page-title' },
      icon('download', 'lg'), el('span', { text: t('dl.title') }), el('span', { class: 'grow' }),
      el('button', { class: 'btn', dataset: { act: 'bookmarks' }, onclick: () => this.bookmarksDialog() }, t('dl.bookmarks')),
      el('button', { class: 'btn', dataset: { act: 'tools' }, onclick: () => this.toolsDialog() }, t('dl.tools')),
      el('button', { class: 'btn', dataset: { act: 'baidu' }, onclick: () => this.baiduDialog() }, t('dl.baidu')),
      el('button', { class: 'btn primary', dataset: { act: 'add' }, onclick: () => this.addDialog() }, t('dl.add'))));
    const tab = (key, label, n, cls) => el('button', {
      class: `xtab${this.filter === key ? ' active' : ''}`, dataset: { filter: key },
      onclick: () => { this.filter = key; this.render(); },
    }, el('span', { text: label }), el('span', { class: `count ${n ? cls : ''}`, text: String(n) }));
    const tabs = el('div', { class: 'dl-tabs' },
      tab('active', t('dl.tabActive'), g.active.length, 'hot'),
      tab('done', t('dl.tabDone'), g.done.length, ''),
      tab('failed', t('dl.tabFailed'), g.failed.length, 'bad'),
      el('span', { class: 'tools-grow' }),
      this.filter === 'done' && g.done.length ? el('button', { class: 'tbtn', onclick: () => this.app.api('dl_clear_done') }, icon('check'), el('span', { text: t('dl.clearDone') })) : null);
    r.append(tabs);
    const list = g[this.filter];
    if (!list.length) {
      r.append(el('div', { class: 'card empty-state' },
        el('p', { text: this.filter === 'active' ? t('dl.emptyActive') : t('dl.empty') }),
        this.filter === 'active' ? el('p', { class: 'note', text: t('dl.emptyHelp') }) : null));
      return;
    }
    const box = el('div', { class: 'dl-list' });
    for (const x of list) box.append(this.row(x));
    r.append(box);
    if (this.filter === 'done' && this.defaults.cache_hours !== undefined) {
      r.append(el('p', { class: 'note', text: t('dl.cacheNote', { h: this.defaults.cache_hours }) }));
    }
  }

  job(x) {
    return x.job ? this.app.transfers?.jobs.get(x.job) : null;
  }

  row(x) {
    const j = this.job(x);
    const title = x.name || x.title || x.url;
    const stages = el('div', { class: 'dl-stages' });
    const cur = x.stages.indexOf(x.stage);
    x.stages.forEach((s, i) => {
      if (s === 'queued') return;
      const state = x.stage === 'failed' || x.stage === 'cancelled' ? (i === 0 ? 'done' : '') : i < cur ? 'done' : i === cur ? 'now' : '';
      stages.append(el('span', { class: `dl-stage ${state}`, dataset: { stage: s } }, t(`dl.stage.${s}`)));
    });
    const main = el('div', { class: 'dl-main' },
      el('div', { class: 'dl-title' }, el('b', { text: title, title }),
        el('span', { class: 'chip', text: t(`dl.kind.${x.kind}`) })),
      el('div', { class: 'dl-sub' },
        el('span', { text: t('dl.to', { dest: x.dest_text }) }),
        el('span', { class: 'sep', text: '·' }),
        el('span', { text: t(`dl.route.${x.route}`) }),
        el('span', { class: 'url', text: x.url, title: x.url })),
      stages);
    // 進度
    if (j && ACTIVE_JOB.has(j.state)) {
      let frac = j.bytes_total > 0 ? j.bytes_done / j.bytes_total : null;
      const indet = frac === null && j.state === 'running';
      const pct = frac === null ? 0 : Math.min(100, Math.round(frac * 1000) / 10);
      const left = j.bytes_total ? `${fmtSize(j.bytes_done)} / ${fmtSize(j.bytes_total)}` : j.bytes_done ? fmtSize(j.bytes_done) : '';
      const right = [];
      if (j.state === 'running' && j.speed > 0) {
        right.push(fmtSpeed(j.speed));
        if (j.bytes_total > j.bytes_done) right.push(t('xfer.eta', { t: fmtDuration((j.bytes_total - j.bytes_done) / j.speed) }));
      }
      if (j.state === 'paused') right.push(t('state.paused'));
      main.append(el('div', { class: 'prog' },
        el('div', { class: `bar ${indet ? 'indet' : ''}` }, el('i', { style: { width: `${pct}%` } })),
        el('small', {}, el('span', { text: left }), el('span', { text: right.join(' · ') }))));
      if (j.message) main.append(el('div', { class: 'note', text: j.message }));
    } else if (x.stage === 'done') {
      const what = [x.bytes ? fmtSize(x.bytes) : '', x.finished ? fmtTime(x.finished) : ''].filter(Boolean).join(' · ');
      if (what) main.append(el('div', { class: 'note', text: what }));
    }
    if (x.message) main.append(el('div', { class: `dl-msg ${x.stage === 'failed' ? 'bad' : ''}`, text: x.message }));
    // 動作
    const acts = el('div', { class: 'xacts' });
    const ab = (ic, label, fn, act) => el('button', { class: 'ibtn', title: label, dataset: { act }, onclick: fn }, icon(ic));
    if (j && ['running', 'scanning', 'queued'].includes(j.state)) acts.append(ab('pause', t('xfer.pause'), () => this.app.api('job_control', { id: j.id, action: 'pause' }), 'pause'));
    if (j && j.state === 'paused') acts.append(ab('play', t('xfer.resume'), () => this.app.api('job_control', { id: j.id, action: 'resume' }), 'resume'));
    if (!['done', 'failed', 'cancelled'].includes(x.stage)) acts.append(ab('x', t('xfer.cancel'), () => this.app.api('dl_cancel', { id: x.id }), 'cancel'));
    if (x.stage === 'failed' || x.stage === 'cancelled') acts.append(ab('refresh', t('xfer.retry'), () => this.app.api('dl_retry', { id: x.id }), 'retry'));
    if (x.stage === 'done' && x.files.length) acts.append(ab('folder', t('dl.show'), () => this.showResult(x), 'show'));
    if (['done', 'failed', 'cancelled'].includes(x.stage)) acts.append(ab('recycle', t('dl.remove'), () => this.remove(x), 'remove'));
    acts.append(ab('link', t('dl.copyLink'), () => this.copyLink(x), 'copy-link'));
    return el('div', { class: `dl-row card ${x.stage}`, dataset: { task: x.id, stage: x.stage } },
      icon(KIND_ICON[x.kind] || 'download', 'lg'), main, acts);
  }

  async copyLink(x) {
    try {
      await navigator.clipboard.writeText(x.url);
      toast(t('dl.linkCopied'), 'ok');
    } catch (e) { toast(x.url); }
  }

  /** 做完的任務：在窗格裡打開結果所在的資料夾。 */
  async showResult(x) {
    const f = x.files[0];
    try {
      const r = await this.app.api('resolve_path', { input: f.replace(/[\\/][^\\/]*$/, '') || f });
      this.app.showPage('files');
      (this.app.active || this.app.panes.left).navigate(r.loc);
    } catch (e) { /* 已經提示 */ }
  }

  async remove(x) {
    if (x.stage !== 'done') {
      const ok = await confirmDialog({ title: t('dl.remove'), body: t('dl.removeUnfinished') });
      if (!ok) return;
    }
    try { await this.app.api('dl_remove', { ids: [x.id] }); } catch (e) { /* 已經提示 */ }
  }

  // ---------- 新增下載 ----------
  destRow(initial) {
    const panes = this.app.panes;
    const usable = (l) => (l && (l.fs === 'remote' || (l.fs === 'local' && l.path)) ? placeText(l) : '');
    const mode = el('select', { dataset: { key: 'dest-kind' } },
      el('option', { value: 'place', text: t('dl.destPlace') }),
      el('option', { value: 'baidu', text: t('dl.destBaidu') }));
    const input = el('input', { type: 'text', value: initial || this.defaults.dest, spellcheck: 'false', dataset: { key: 'dest' } });
    const btns = el('div', { class: 'row-inline' },
      el('button', { class: 'btn', onclick: () => { input.value = usable(panes.left?.loc) || input.value; changed(); }, text: t('sync.useLeft') }),
      el('button', { class: 'btn', onclick: () => { input.value = usable(panes.right?.loc) || input.value; changed(); }, text: t('sync.useRight') }),
      el('button', { class: 'btn', onclick: () => { input.value = this.defaults.dest; changed(); }, text: t('dl.useDefault') }));
    const help = el('p', { class: 'note' });
    let onChange = () => {};
    const changed = () => {
      const baidu = mode.value === 'baidu';
      btns.style.display = baidu ? 'none' : '';
      if (baidu && (!input.value || !input.value.startsWith('/'))) input.value = '/';
      if (!baidu && input.value === '/') input.value = this.defaults.dest;
      help.textContent = baidu ? t('dl.destBaiduHelp') : t('dl.destHelp');
      onChange();
    };
    mode.addEventListener('change', changed);
    input.addEventListener('input', () => onChange());
    const node = el('div', { class: 'dl-dest' },
      el('label', { class: 'field' }, el('span', { text: t('dl.dest') }), el('div', { class: 'row-inline' }, mode, input)),
      btns, help);
    return {
      node,
      init: () => changed(),
      onChange: (f) => { onChange = f; },
      value: () => (mode.value === 'baidu' ? { baidu: input.value.trim() || '/' } : { dest: input.value.trim() }),
    };
  }

  mediaRow() {
    const d = this.defaults.media || {};
    const mode = el('select', { dataset: { key: 'media-mode' } }, ...MEDIA_MODES.map((m) => el('option', { value: m, text: t(`dl.media.${m}`), selected: m === (d.mode || 'video') })));
    const height = el('select', { dataset: { key: 'media-height' } }, ...HEIGHTS.map((h) => el('option', { value: String(h), text: `${h}p`, selected: h === (d.max_height || 1080) })));
    const playlist = el('input', { type: 'checkbox', dataset: { key: 'playlist' } });
    const heightLabel = el('label', { class: 'field inline' }, el('span', { text: t('dl.maxHeight') }), height);
    mode.addEventListener('change', () => { heightLabel.style.display = mode.value === 'video' ? '' : 'none'; });
    const node = el('div', { class: 'dl-media' },
      el('div', { class: 'sec-h', text: t('dl.mediaTitle') }),
      el('div', { class: 'row-inline wrap' },
        el('label', { class: 'field inline' }, el('span', { text: t('dl.mediaMode') }), mode),
        heightLabel),
      el('label', { class: 'check' }, playlist, el('span', { text: t('dl.playlist') })),
      el('p', { class: 'note', text: t('dl.mediaHelp') }));
    return {
      node,
      value: () => ({ mode: mode.value, max_height: Number(height.value), playlist: playlist.checked }),
    };
  }

  async addDialog(prefill = '') {
    const text = el('textarea', { class: 'dl-links', spellcheck: 'false', placeholder: t('dl.linksPlaceholder'), dataset: { key: 'links' } });
    text.value = prefill;
    const pw = el('input', { type: 'text', spellcheck: 'false', autocomplete: 'off', dataset: { key: 'password' } });
    const dest = this.destRow();
    const media = this.mediaRow();
    const list = el('div', { class: 'dl-preview' });
    const summary = el('div', { class: 'note' });
    const err = el('div', { class: 'note err-text' });
    let items = [];
    let addBtn;
    const renderPreview = () => {
      clear(list);
      const ok = items.filter((i) => i.route && !i.problem);
      const bad = items.filter((i) => i.problem);
      media.node.style.display = items.some((i) => ['video', 'page', 'short_link'].includes(i.kind)) ? '' : 'none';
      summary.textContent = items.length ? t('dl.previewSummary', { ok: ok.length, bad: bad.length }) : '';
      if (addBtn) {
        addBtn.disabled = !ok.length;
        addBtn.textContent = ok.length ? t('dl.addN', { n: ok.length }) : t('dl.add');
      }
      for (const i of items) {
        const row = el('div', { class: `dl-pv${i.problem ? ' bad' : ''}`, dataset: { kind: i.kind } },
          el('span', { class: 'chip', text: t(`dl.kind.${i.kind}`) }),
          el('div', { class: 'dl-pv-main' },
            el('div', { class: 'url', text: i.url, title: i.url }),
            el('div', { class: i.problem ? 'err-text' : 'note' },
              i.problem || [t(`dl.route.${i.route}`), i.password ? t('dl.hasPassword') : '', i.note || ''].filter(Boolean).join(' · '))));
        if (i.kind === 'pikpak_share') row.append(el('button', { class: 'btn', onclick: () => this.app.api('open_url', { url: i.url }), text: t('dl.openBrowser') }));
        list.append(row);
      }
    };
    const refresh = debounce(async () => {
      err.textContent = '';
      if (!text.value.trim()) { items = []; renderPreview(); return; }
      try {
        const r = await call('dl_preview', { text: text.value, password: pw.value || null, ...dest.value() });
        items = r.items;
      } catch (e) {
        items = [];
        err.textContent = errText(e);
      }
      renderPreview();
    }, 350);
    text.addEventListener('input', refresh);
    pw.addEventListener('input', refresh);
    dest.onChange(refresh);
    const added = await modal((close) => {
      const submit = async () => {
        err.textContent = '';
        try {
          const r = await call('dl_add', { text: text.value, password: pw.value || null, media: media.value(), ...dest.value() });
          close(r);
        } catch (e) { err.textContent = errText(e); }
      };
      addBtn = el('button', { class: 'btn primary', dataset: { act: 'submit' }, onclick: submit, text: t('dl.add'), disabled: true });
      return el('div', {},
        el('div', { class: 'dlg-h', text: t('dl.addTitle') }),
        el('div', { class: 'dlg-b' },
          el('label', { class: 'field' }, el('span', { text: t('dl.links') }), text),
          el('label', { class: 'field' }, el('span', { text: t('dl.password') }), pw),
          dest.node,
          media.node,
          summary, list, err),
        el('div', { class: 'dlg-f' },
          el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.cancel') }),
          addBtn));
    }, { wide: true, onOpen: () => { dest.init(); renderPreview(); if (prefill) refresh(); } });
    if (added) {
      const n = added.added.length;
      if (n) toast(t('dl.added', { n }), 'ok');
      if (added.skipped.length) toast(t('dl.skippedN', { n: added.skipped.length }), 'bad');
      this.filter = 'active';
      this.app.showPage('downloads');
    }
  }

  // ---------- 書籤匯入 ----------
  async bookmarksDialog() {
    let sources = [];
    try { sources = (await call('dl_bookmark_sources')).sources; } catch (e) { /* 沒有就算了 */ }
    const path = el('input', { type: 'text', spellcheck: 'false', placeholder: t('dl.bmPathHint'), dataset: { key: 'bm-path' } });
    const body = el('div', {});
    const err = el('div', { class: 'note err-text' });
    const dest = this.destRow();
    let pv = null;
    let checks = [];
    let addBtn;
    const count = () => checks.filter((c) => c.cb.checked).length;
    const updateBtn = () => {
      const n = count();
      if (addBtn) { addBtn.disabled = !n; addBtn.textContent = n ? t('dl.addN', { n }) : t('dl.add'); }
    };
    const show = () => {
      clear(body);
      checks = [];
      if (!pv) return;
      const counts = Object.entries(pv.counts).map(([k, v]) => `${k} ${v}`).join('　');
      body.append(el('p', {}, t('dl.bmSummary', { n: pv.total, dup: pv.duplicates, ign: pv.ignored })), el('p', { class: 'note', text: counts }));
      if (pv.capped) body.append(el('p', { class: 'note warn-text', text: t('dl.bmCapped') }));
      const tools = el('div', { class: 'row-inline' },
        el('button', { class: 'btn', onclick: () => { for (const c of checks) c.cb.checked = c.item.kind !== 'page'; updateBtn(); }, text: t('dl.bmSelectDl') }),
        el('button', { class: 'btn', onclick: () => { for (const c of checks) c.cb.checked = false; updateBtn(); }, text: t('dl.bmSelectNone') }));
      const listBox = el('div', { class: 'dl-bm-list' });
      const max = 2000;
      for (const it of pv.items.slice(0, max)) {
        const cb = el('input', { type: 'checkbox', checked: it.checked, onchange: updateBtn });
        checks.push({ cb, item: it });
        listBox.append(el('label', { class: 'dl-bm', dataset: { kind: it.kind } }, cb,
          el('span', { class: 'chip', text: t(`dl.kind.${it.kind}`) }),
          el('span', { class: 'dl-bm-t', text: it.title || it.url, title: it.url }),
          el('span', { class: 'note', text: it.folder })));
      }
      if (pv.items.length > max) listBox.append(el('p', { class: 'note', text: t('dl.bmTooMany', { n: pv.items.length - max }) }));
      body.append(tools, listBox, dest.node);
      dest.init();
      updateBtn();
    };
    const read = async (p) => {
      err.textContent = '';
      path.value = p;
      try {
        pv = await call('dl_bookmarks', { path: p });
        show();
      } catch (e) { err.textContent = errText(e); }
    };
    const r = await modal((close) => {
      addBtn = el('button', {
        class: 'btn primary', disabled: true, dataset: { act: 'submit' },
        onclick: async () => {
          const urls = checks.filter((c) => c.cb.checked).map((c) => c.item.url);
          try {
            close(await call('dl_add', { text: urls.join('\n'), ...dest.value() }));
          } catch (e) { err.textContent = errText(e); }
        },
        text: t('dl.add'),
      });
      return el('div', {},
        el('div', { class: 'dlg-h', text: t('dl.bmTitle') }),
        el('div', { class: 'dlg-b' },
          el('p', { class: 'note', text: t('dl.bmHelp') }),
          sources.length ? el('div', { class: 'row-inline wrap' }, ...sources.map((s) => el('button', { class: 'btn', title: s.path, onclick: () => read(s.path), text: s.label }))) : null,
          el('label', { class: 'field' }, el('span', { text: t('dl.bmPath') }), el('div', { class: 'row-inline' }, path, el('button', { class: 'btn', dataset: { act: 'read' }, onclick: () => read(path.value.trim()), text: t('dl.bmRead') }))),
          body, err),
        el('div', { class: 'dlg-f' },
          el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.cancel') }),
          addBtn));
    }, { wide: true });
    if (r) {
      toast(t('dl.added', { n: r.added.length }), 'ok');
      this.filter = 'active';
      this.app.showPage('downloads');
    }
  }

  // ---------- 工具 ----------
  async toolsDialog() {
    const box = el('div', { class: 'dl-tools' });
    const fill = async () => {
      let st;
      try { st = await call('tools'); } catch (e) { box.textContent = errText(e); return; }
      clear(box);
      for (const x of st.tools) {
        const btn = el('button', {
          class: `btn${x.found ? '' : ' primary'}`, dataset: { tool: x.id },
          onclick: async () => {
            btn.disabled = true;
            try {
              const { id } = await call('tool_install', { id: x.id });
              const v = await watchJob(id, (v) => { btn.textContent = v.bytes_total ? `${Math.round((v.bytes_done / v.bytes_total) * 100)}%` : t('dl.installing'); });
              if (v.state === 'done') toast(v.message || t('dl.installed', { name: x.label }), 'ok');
              else toast(v.message || t('err.generic'), 'bad');
            } catch (e) { toast(errText(e), 'bad'); }
            fill();
          },
          text: x.found ? (x.managed ? t('dl.update') : t('dl.installOwn')) : t('dl.install'),
        });
        box.append(el('div', { class: 'dl-tool', dataset: { tool: x.id, found: x.found ? '1' : '0' } },
          el('div', { class: 'dl-tool-main' },
            el('b', { text: x.label }),
            el('span', { class: 'note', text: x.purpose }),
            el('span', { class: x.found ? 'ok-text' : 'note' }, x.found ? `${x.version || t('dl.found')}${x.managed ? '' : ` · ${x.path}`}` : t('dl.missing'))),
          btn));
      }
      box.append(el('p', { class: 'note', text: t('dl.toolsHelp', { dir: st.dir }) }));
    };
    await modal((close) => {
      fill();
      return el('div', {},
        el('div', { class: 'dlg-h', text: t('dl.toolsTitle') }),
        el('div', { class: 'dlg-b' }, box),
        el('div', { class: 'dlg-f' }, el('button', { class: 'btn primary', onclick: () => close(null), text: t('dlg.close') })));
    }, { wide: true });
  }

  // ---------- 百度登入 ----------
  async baiduDialog() {
    let st = { installed: false, user: null };
    try { st = await call('baidu_status'); } catch (e) { /* 當作沒裝 */ }
    const bduss = el('input', { type: 'password', autocomplete: 'off', spellcheck: 'false', dataset: { key: 'bduss' } });
    const stoken = el('input', { type: 'password', autocomplete: 'off', spellcheck: 'false', dataset: { key: 'stoken' } });
    const msg = el('div', { class: 'note err-text' });
    await modal((close) => {
      const login = async () => {
        msg.textContent = '';
        try {
          const { id } = await call('baidu_login', { bduss: bduss.value, stoken: stoken.value });
          msg.textContent = t('dl.baiduLoggingIn');
          const v = await watchJob(id);
          if (v.state === 'done') {
            toast(t('dl.baiduOk', { user: v.result?.user || '' }), 'ok');
            close(true);
          } else msg.textContent = v.message || t('err.generic');
        } catch (e) { msg.textContent = errText(e); }
      };
      return el('div', {},
        el('div', { class: 'dlg-h', text: t('dl.baiduTitle') }),
        el('div', { class: 'dlg-b' },
          st.user ? el('p', { class: 'ok-text', text: t('dl.baiduAs', { user: st.user }) }) : null,
          st.installed ? null : el('div', { class: 'banner' }, icon('warn'), el('div', {}, t('dl.baiduNeedTool'), ' ',
            el('button', { class: 'btn', onclick: () => { close(null); this.toolsDialog(); }, text: t('dl.tools') }))),
          el('p', { text: t('dl.baiduHelp') }),
          el('p', { class: 'note', text: t('dl.baiduRisk') }),
          el('label', { class: 'field' }, el('span', { text: 'BDUSS' }), bduss),
          el('label', { class: 'field' }, el('span', { text: 'STOKEN' }), stoken),
          msg),
        el('div', { class: 'dlg-f' },
          el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.cancel') }),
          el('button', { class: 'btn primary', disabled: !st.installed, onclick: login, text: t('dl.baiduLogin') })));
    }, { wide: true });
  }
}

/** 檔案窗格的右鍵選單：PikPak 上的壓縮檔可以雲端解壓。 */
export function pikpakMenuItem(app, loc, entry, service) {
  if (service !== 'pikpak' || entry.kind === 'dir' || !/\.(zip|rar|7z|tar|gz|tgz)$/i.test(entry.name)) return null;
  return {
    icon: 'archive', label: t('dl.decompress'),
    run: async () => {
      try {
        const r = await app.api('pikpak_decompress', { loc });
        const res = r.result || {};
        toast(t('dl.decompressed', { n: res.Decompressed ?? '?', e: res.Errors ?? 0 }), 'ok');
      } catch (e) { /* 已經提示 */ }
    },
  };
}

