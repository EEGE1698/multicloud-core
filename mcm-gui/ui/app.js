// 進入點：載入設定與資料、建立左右窗格、側欄、工具列、傳輸面板、同步頁、設定頁，接上後端事件。

import { call, on } from './api.js';
import { t, setLanguage } from './i18n.js';
import { el, icon, clear, fmtSize, fmtSpeed, locText, sameLoc, errText, debounce } from './util.js';
import { confirmDialog, toast, dialogOpen, hideMenu } from './dialogs.js';
import { Pane } from './pane.js';
import { Transfers } from './transfers.js';
import { SyncPage } from './sync.js';
import { SettingsPage } from './settings.js';
import { DownloadsPage } from './downloads.js';
import { openAddAccount, accountMenu, serviceBadge } from './accounts.js';

const app = {
  info: {},
  sep: '\\',
  settings: {},
  places: { drives: [], folders: [], favorites: [], accounts: [] },
  pairs: [],
  panes: {},
  active: null,
  clipboard: null,
  page: 'files',

  async api(cmd, args = {}, { quiet = false } = {}) {
    try {
      return await call(cmd, args);
    } catch (e) {
      if (!quiet) toast(errText(e), 'bad');
      throw e;
    }
  },

  other(p) {
    return p === this.panes.left ? this.panes.right : this.panes.left;
  },

  setActive(p) {
    if (this.active === p) return;
    this.active = p;
    for (const x of Object.values(this.panes)) x.root.classList.toggle('active', x === p);
  },

  onPaneMoved() {
    renderSidebar();
    saveLocations();
  },

  isFavorite(loc) {
    return this.places.favorites.some((f) => sameLoc(f, loc));
  },

  async toggleFavorite(loc, forceAdd = false) {
    const cmd = !forceAdd && this.isFavorite(loc) ? 'favorite_remove' : 'favorite_add';
    const r = await this.api(cmd, { loc });
    this.places.favorites = r.favorites;
    renderSidebar();
    for (const p of Object.values(this.panes)) p.renderTools();
  },

  setClipboard(op, pane) {
    const locs = pane.selectedLocs();
    if (!locs.length) return;
    this.clipboard = { op, locs, from: pane.loc, names: pane.selectedEntries().map((e) => e.name) };
    for (const p of Object.values(this.panes)) p.renderRows();
  },

  paste(pane) {
    const c = this.clipboard;
    if (!c || !c.locs.length) return;
    this.transfer(c.op, c.locs, pane.loc);
    if (c.op === 'move') this.clipboard = null;
  },

  transfer(op, locs, dest) {
    if (!locs.length) return;
    if (dest.fs === 'local' && dest.path === '') { toast(t('dlg.computerNoOp')); return; }
    const norm = (p) => p.replace(/[\\/]+$/, '');
    const parentOf = (l) => (l.fs === 'remote' ? l.path.replace(/\/?[^/]*$/, '') : (l.path.replace(/[\\/][^\\/]*$/, '') || l.path));
    const sameFolder = (l) => l.fs === dest.fs && (l.remote || '') === (dest.remote || '') && norm(parentOf(l)) === norm(dest.path);
    if (op === 'move' && locs.every(sameFolder)) { toast(t('dlg.sameFolder')); return; }
    this.startJob({ op, sources: locs, dest });
  },

  async startJob(spec) {
    try {
      await this.api('start', { spec });
      if (transfers.collapsed) { transfers.collapsed = false; transfers.root.classList.remove('collapsed'); }
      transfers.tab = 'active';
      transfers.render();
    } catch (e) { /* 已經提示 */ }
  },

  async confirmRecycle(n) {
    if (!this.settings.confirm_recycle) return true;
    const r = await confirmDialog({
      title: t('dlg.recycleTitle'),
      body: t('dlg.recycleBody', { n }),
      ok: t('pane.recycle'),
      extra: () => {
        const cb = el('input', { type: 'checkbox' });
        return { node: el('label', { class: 'check' }, cb, t('dlg.dontAsk')), value: () => ({ dontAsk: cb.checked }) };
      },
    });
    if (!r) return false;
    if (r.dontAsk) this.api('settings_set', { patch: { confirm_recycle: false } }).catch(() => {});
    return true;
  },

  newPairFromPanes() {
    syncPage.addPair();
  },

  showPage(name) {
    this.page = name;
    document.getElementById('page-files').hidden = name !== 'files';
    document.getElementById('page-sync').hidden = name !== 'sync';
    document.getElementById('page-downloads').hidden = name !== 'downloads';
    document.getElementById('page-settings').hidden = name !== 'settings';
    if (name === 'sync') syncPage.render();
    if (name === 'downloads') { downloadsPage.render(); downloadsPage.load(); }
    if (name === 'settings') settingsPage.render();
    renderNav();
  },

  setSpeed(bps) {
    const s = document.getElementById('speed');
    s.hidden = !bps;
    clear(s);
    if (bps) s.append(icon('sync'), `${t('speed.label')} ${fmtSpeed(bps)}`);
  },

  problemCount() {
    return this.pairs.reduce((n, p) => n + (p.last?.problems?.length || 0), 0);
  },

  async reloadJobs() {
    const r = await this.api('jobs', {}, { quiet: true });
    transfers.setAll(r.jobs);
  },
};

let transfers;
let syncPage;
let settingsPage;
let downloadsPage;

const saveLocations = debounce(() => {
  const left = app.panes.left?.loc;
  const right = app.panes.right?.loc;
  if (!left || !right) return;
  if (sameLoc(left, app.settings.left) && sameLoc(right, app.settings.right)) return;
  app.api('settings_set', { patch: { left, right } }, { quiet: true }).catch(() => {});
}, 1200);

function applyTheme() {
  const pref = app.settings.theme || 'system';
  const dark = pref === 'dark' || (pref === 'system' && matchMedia('(prefers-color-scheme: dark)').matches);
  document.documentElement.dataset.theme = dark ? 'dark' : 'light';
}

function applySettings(s, { rerender = true } = {}) {
  const langChanged = s.language !== app.settings.language;
  const hiddenChanged = s.show_hidden !== app.settings.show_hidden;
  app.settings = s;
  setLanguage(s.language);
  document.title = t('appName');
  applyTheme();
  if (!rerender) return;
  if (langChanged) {
    renderNav();
    renderSidebar();
    for (const p of Object.values(app.panes)) p.renderAll();
    transfers.render();
  }
  if (hiddenChanged) for (const p of Object.values(app.panes)) p.refresh();
  if (app.page === 'sync') syncPage.render();
  if (app.page === 'downloads') downloadsPage.render();
  if (app.page === 'settings') settingsPage.render();
}

// ---------- 工具列 ----------
function renderNav() {
  const nav = document.getElementById('nav');
  clear(nav);
  const btn = (page, ic, label, n = 0) => el('button', {
    class: `nav-btn${app.page === page ? ' active' : ''}`,
    onclick: () => app.showPage(page),
    dataset: { page },
  }, icon(ic), el('span', { text: label }), n ? el('span', { class: 'count hot', text: String(n) }) : null);
  const soon = (ic, label) => el('button', { class: 'nav-btn', disabled: true, title: t('nav.nextTip') },
    icon(ic), el('span', { text: label }), el('span', { class: 'badge-next', text: t('nav.next') }));
  nav.append(
    btn('files', 'panes', t('nav.files')),
    btn('sync', 'sync', t('nav.sync')),
    el('button', { class: 'nav-btn', dataset: { page: 'add-account' }, onclick: () => openAddAccount(app) }, icon('cloud'), el('span', { text: t('nav.addAccount') })),
    btn('downloads', 'download', t('nav.downloads'), downloadsPage?.activeCount() || 0),
    soon('device', t('nav.devices')),
    soon('search', t('nav.search')),
    btn('settings', 'gear', t('nav.settings')),
  );
}

// ---------- 側欄 ----------
function renderSidebar() {
  const side = document.getElementById('sidebar');
  clear(side);
  const cur = app.active?.loc;
  const item = (ic, label, loc, sub = null, extra = {}) => {
    const n = el('div', {
      class: `side-item${loc && cur && sameLoc(loc, cur) ? ' active' : ''}`,
      title: loc ? locText(loc) : label,
      onclick: () => { if (loc) { app.showPage('files'); (app.active || app.panes.left).navigate(loc); } },
      ...extra,
    }, icon(ic), el('span', { class: 'lbl' }, label, sub));
    if (loc) {
      n.addEventListener('dragover', (e) => { if (e.dataTransfer.types.includes('application/x-mcm')) { e.preventDefault(); n.classList.add('drop'); } });
      n.addEventListener('dragleave', () => n.classList.remove('drop'));
      n.addEventListener('drop', (e) => {
        n.classList.remove('drop');
        const raw = e.dataTransfer.getData('application/x-mcm');
        if (!raw) return;
        e.preventDefault();
        app.transfer(e.shiftKey ? 'move' : 'copy', JSON.parse(raw), loc);
      });
    }
    return n;
  };
  const sec = (title, ...children) => el('div', { class: 'side-sec' }, el('div', { class: 'side-h', text: title }), ...children);

  side.append(sec(t('side.local'),
    item('computer', t('computer'), { fs: 'local', path: '' }),
    ...app.places.drives.map((d) => {
      const used = d.total ? 1 - d.free / d.total : 0;
      const sub = d.total ? el('span', { class: 'sub' },
        t('side.free', { free: fmtSize(d.free), total: fmtSize(d.total) }),
        el('div', { class: `meter${used > 0.92 ? ' full' : ''}` }, el('i', { style: { width: `${Math.round(used * 100)}%` } }))) : null;
      const short = d.path.replace(/[\\/]$/, '') || d.path;
      const label = d.label ? `${d.label} (${short})` : d.path;
      return item(d.removable ? 'usb' : 'drive', label, { fs: 'local', path: d.path }, sub);
    })));

  const folderIcon = { desktop: 'desktop', documents: 'doc', downloads: 'download', pictures: 'image', videos: 'video', music: 'audio', home: 'home' };
  side.append(sec(t('side.folders'), ...app.places.folders.map((f) => item(folderIcon[f.key] || 'folder', t(`folder.${f.key}`), { fs: 'local', path: f.path }))));

  const favs = app.places.favorites.map((loc) => {
    const name = loc.path.split(/[\\/]/).filter(Boolean).pop() || (loc.fs === 'remote' ? loc.remote : loc.path);
    const n = item(loc.fs === 'remote' ? 'cloud' : 'star', name, loc);
    n.addEventListener('contextmenu', (e) => {
      e.preventDefault();
      import('./dialogs.js').then(({ showMenu }) => showMenu(e.clientX, e.clientY, [
        { icon: 'x', label: t('pane.unfavorite'), run: () => app.toggleFavorite(loc) },
      ]));
    });
    return n;
  });
  side.append(sec(t('side.favorites'), ...(favs.length ? favs : [el('div', { class: 'side-note', text: t('side.noFavorites') })])));

  const accts = (app.places.accounts || []).map((a) => {
    const loc = { fs: 'remote', remote: a.name, path: '' };
    const n = item('cloud', a.name, loc, null, { dataset: { account: a.name } });
    n.querySelector('svg')?.replaceWith(serviceBadge(a.service));
    n.addEventListener('contextmenu', (e) => { e.preventDefault(); accountMenu(app, a, e.clientX, e.clientY); });
    return n;
  });
  side.append(sec(t('side.clouds'),
    ...(accts.length ? accts : [el('div', { class: 'side-note', text: t('side.noAccounts') })]),
    el('div', { class: 'side-item side-add', onclick: () => openAddAccount(app) }, icon('plus'), el('span', { class: 'lbl', text: t('nav.addAccount') }))));

  const pairItems = app.pairs.map((p) => {
    const st = p.last?.status;
    const running = transfers?.activeSyncFor(p);
    const dot = running ? 'run' : st === 'in_sync' || st === 'done' ? 'ok' : st === 'problems' ? 'warn' : st ? 'bad' : '';
    const name = (x) => x.split(/[\\/:]/).filter(Boolean).pop() || x;
    const arrow = (p.mode || 'two_way') === 'two_way' ? '⇄' : '→';
    return el('div', { class: 'side-item', title: `${p.a} ${arrow} ${p.b}`, onclick: () => { syncPage.selected = p.id; app.showPage('sync'); } },
      el('span', { class: `dot ${dot}` }), el('span', { class: 'lbl', text: `${name(p.a)} ${arrow} ${name(p.b)}` }));
  });
  side.append(sec(t('side.pairs'), ...(pairItems.length ? pairItems : [el('div', { class: 'side-note', text: t('side.noPairs') })])));
}

// ---------- 分隔條 ----------
function initSplitter() {
  const sp = document.getElementById('splitter');
  const panes = document.getElementById('panes');
  sp.addEventListener('mousedown', (e) => {
    e.preventDefault();
    sp.classList.add('drag');
    const rect = panes.getBoundingClientRect();
    const move = (ev) => {
      const x = Math.max(260, Math.min(rect.width - 266, ev.clientX - rect.left));
      panes.style.gridTemplateColumns = `${x}px 6px minmax(260px, 1fr)`;
    };
    const up = () => {
      sp.classList.remove('drag');
      document.removeEventListener('mousemove', move);
      document.removeEventListener('mouseup', up);
    };
    document.addEventListener('mousemove', move);
    document.addEventListener('mouseup', up);
  });
  sp.addEventListener('dblclick', () => { panes.style.gridTemplateColumns = ''; });
}

async function reloadPlaces() {
  app.places = await app.api('places', {}, { quiet: true });
  renderSidebar();
}

async function reloadPairs() {
  const r = await app.api('pairs', {}, { quiet: true });
  app.pairs = r.pairs;
  syncPage.setPairs(app.pairs);
  renderSidebar();
  transfers.render();
}

const refreshPanes = debounce(() => {
  for (const p of Object.values(app.panes)) p.refresh();
  reloadPlaces();
}, 250);

async function startLoc(saved, folderKey) {
  if (saved) return saved;
  const f = app.places.folders.find((x) => x.key === folderKey) || app.places.folders.find((x) => x.key === 'home');
  return f ? { fs: 'local', path: f.path } : { fs: 'local', path: '' };
}

async function main() {
  app.info = await app.api('app_info');
  app.sep = app.info.platform === 'windows' ? '\\' : '/';
  applySettings(await app.api('settings_get'), { rerender: false });
  matchMedia('(prefers-color-scheme: dark)').addEventListener('change', applyTheme);
  app.places = await app.api('places');
  const pairs = await app.api('pairs');
  app.pairs = pairs.pairs;

  transfers = new Transfers(app, document.getElementById('transfers'));
  app.transfers = transfers;
  app.reloadPlaces = reloadPlaces;
  syncPage = new SyncPage(app, document.getElementById('page-sync'));
  downloadsPage = new DownloadsPage(app, document.getElementById('page-downloads'));
  app.downloads = downloadsPage;
  app.renderNav = renderNav;
  settingsPage = new SettingsPage(app, document.getElementById('page-settings'));
  syncPage.setPairs(app.pairs);

  const left = await startLoc(app.settings.left, 'documents');
  const right = await startLoc(app.settings.right, 'downloads');
  app.panes.left = new Pane(app, 'left', document.getElementById('pane-left'), left);
  app.panes.right = new Pane(app, 'right', document.getElementById('pane-right'), right);
  app.setActive(app.panes.left);
  renderNav();
  renderSidebar();
  initSplitter();

  for (const p of Object.values(app.panes)) {
    try {
      await p.load(p.loc);
    } catch (e) {
      await p.load({ fs: 'local', path: '' }).catch(() => {});
    }
  }
  app.panes.left.focus();

  on('jobs', (payload) => {
    transfers.update(payload.jobs);
    if (app.page === 'sync') syncPage.render();
    if ((payload.jobs || []).some((j) => j.kind === 'download')) downloadsPage.onJobs();
  });
  on('jobs_cleared', () => app.reloadJobs());
  on('fs_changed', () => refreshPanes());
  on('pairs', () => reloadPairs());
  on('settings', (s) => applySettings(s));
  on('places_changed', () => reloadPlaces());
  on('accounts', () => reloadPlaces());
  // 自動同步跑完的通知（視窗開著時顯示在右下角；視窗版另外跳系統通知）。
  on('notify', (n) => toast(`${n.title}：${n.body}`, n.level === 'warn' ? 'bad' : 'ok'));
  on('resync', () => { app.reloadJobs(); reloadPairs(); refreshPanes(); });
  await app.reloadJobs();
  await downloadsPage.load();

  document.addEventListener('keydown', (e) => {
    if (dialogOpen()) return;
    if (e.key === 'Escape') hideMenu();
    // 不在任何輸入框裡時，Ctrl+1 / Ctrl+2 切換左右窗格。
    if ((e.ctrlKey || e.metaKey) && (e.key === '1' || e.key === '2') && app.page === 'files') {
      e.preventDefault();
      (e.key === '1' ? app.panes.left : app.panes.right).focus();
    }
  });
  window.__mcm = app; // 測試用
  document.body.dataset.ready = '1';
}

main().catch((e) => {
  console.error(e);
  document.body.append(el('div', { class: 'toast bad', style: { position: 'fixed', left: '16px', top: '60px' }, text: `啟動失敗：${errText(e)}` }));
});
