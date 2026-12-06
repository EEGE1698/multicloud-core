// 一個檔案窗格：分頁、路徑列、工具列、檔案清單（虛擬捲動）、狀態列；選取、鍵盤、拖放、右鍵選單。

import { el, icon, clear, fmtSize, fmtTime, kindInfo, naturalCompare, extOf, locText, sameLoc, errText } from './util.js';
import { t } from './i18n.js';
import { promptDialog, showMenu, toast } from './dialogs.js';
import { pikpakMenuItem } from './downloads.js';

const ROW = 26;
let drag = null; // 進行中的拖放：{ pane, locs, from, volume }

/** 游標旁的「搬移到／複製到」標示（跟檔案總管一樣，放開前就知道會做什麼）。 */
function dragLabel() {
  let n = document.getElementById('drag-label');
  if (!n) {
    n = el('div', { id: 'drag-label', class: 'drag-label', hidden: true });
    document.body.append(n);
  }
  return n;
}

function hideDragLabel() {
  const n = document.getElementById('drag-label');
  if (n) n.hidden = true;
}

/**
 * 拖放要做什麼。跟檔案總管一樣：Ctrl＝複製、Shift＝搬移；
 * 都沒按時，同一顆碟（同一個雲端帳號）＝搬移，不同碟＝複製（設定成「一律複製」就都是複製）。
 */
export function dragOp(e, srcVolume, dstVolume, mode) {
  if (e.ctrlKey || e.metaKey) return 'copy';
  if (e.shiftKey) return 'move';
  if (mode === 'copy') return 'copy';
  return srcVolume && dstVolume && srcVolume === dstVolume ? 'move' : 'copy';
}

export function joinLoc(loc, name, sep) {
  if (loc.fs !== 'local') return { ...loc, path: loc.path ? `${loc.path}/${name}` : name };
  const base = loc.path;
  if (base.endsWith(sep) || base.endsWith('/')) return { fs: 'local', path: base + name };
  return { fs: 'local', path: base + sep + name };
}

export class Pane {
  constructor(app, id, root, startLoc) {
    this.app = app;
    this.id = id;
    this.root = root;
    this.tabs = [{ loc: startLoc, back: [], fwd: [] }];
    this.tabIndex = 0;
    this.listing = null;
    this.view = [];
    this.sel = new Set();
    this.anchor = -1;
    this.cursor = -1;
    this.sort = { key: 'name', dir: 1 };
    this.filter = '';
    this.loading = false;
    this.error = null;
    this.editingPath = false;
    this.typeahead = { text: '', at: 0 };
    this.build();
    new ResizeObserver(() => this.onResize()).observe(this.root);
  }

  get tab() { return this.tabs[this.tabIndex]; }
  get loc() { return this.tab.loc; }
  get isComputer() { return this.loc.fs === 'local' && this.loc.path === ''; }

  // ---------- 骨架 ----------
  build() {
    const r = this.root;
    clear(r);
    this.tabsEl = el('div', { class: 'tabs' });
    this.pathEl = el('div', { class: 'pathbar' });
    this.toolsEl = el('div', { class: 'pane-tools' });
    this.toolBtns = el('div', { style: { display: 'contents' } });
    this.filterEl = el('input', { class: 'filter', type: 'search', placeholder: t('pane.filter'), spellcheck: 'false' });
    this.filterEl.addEventListener('input', () => { this.filter = this.filterEl.value; this.applyView(); });
    this.filterEl.addEventListener('keydown', (e) => {
      if (e.key === 'Escape') { this.filterEl.value = ''; this.filter = ''; this.applyView(); this.listEl.focus(); }
      if (e.key === 'ArrowDown' || e.key === 'Enter') { e.preventDefault(); this.focus(); }
    });
    this.toolsEl.append(this.toolBtns, this.filterEl);
    this.bannerEl = el('div', { class: 'banner', hidden: true });
    this.headEl = el('div', { class: 'list-head' });
    this.listEl = el('div', { class: 'list', tabindex: '0' });
    this.spacerEl = el('div', { class: 'spacer' });
    this.listEl.append(this.spacerEl);
    this.statusEl = el('div', { class: 'pane-status' });
    r.append(this.tabsEl, this.pathEl, this.toolsEl, this.bannerEl, this.headEl, this.listEl, this.statusEl);
    r.addEventListener('mousedown', () => this.app.setActive(this));
    this.listEl.addEventListener('scroll', () => this.scheduleRows());
    this.listEl.addEventListener('mousedown', (e) => this.onListMouseDown(e));
    this.listEl.addEventListener('dblclick', (e) => this.onDblClick(e));
    this.listEl.addEventListener('contextmenu', (e) => this.onContextMenu(e));
    this.listEl.addEventListener('keydown', (e) => this.onKey(e));
    this.listEl.addEventListener('dragstart', (e) => this.onDragStart(e));
    this.listEl.addEventListener('dragend', () => { drag = null; this.clearDrop(); hideDragLabel(); });
    this.listEl.addEventListener('dragover', (e) => this.onDragOver(e));
    this.listEl.addEventListener('dragleave', (e) => { if (!this.listEl.contains(e.relatedTarget)) { this.clearDrop(); hideDragLabel(); } });
    this.listEl.addEventListener('drop', (e) => this.onDrop(e));
    this.renderAll();
  }

  onResize() {
    this.root.classList.toggle('narrow', this.root.clientWidth < 600);
    this.scheduleRows();
  }

  renderAll() {
    this.renderTabs();
    this.renderPath();
    this.renderTools();
    this.renderBanner();
    this.renderHead();
    this.renderRows();
    this.renderStatus();
  }

  // ---------- 分頁 ----------
  renderTabs() {
    clear(this.tabsEl);
    this.tabs.forEach((tb, i) => {
      const remote = tb.loc.fs === 'remote';
      const name = tb.loc.fs === 'local' && tb.loc.path === '' ? t('computer') : (tb.loc.path.split(/[\\/]/).filter(Boolean).pop() || (remote ? tb.loc.remote : tb.loc.path));
      const x = this.tabs.length > 1
        ? el('button', { class: 'x', title: t('pane.closeTab'), onclick: (e) => { e.stopPropagation(); this.closeTab(i); } }, icon('x'))
        : null;
      this.tabsEl.append(el('div', {
        class: `tab${i === this.tabIndex ? ' active' : ''}`,
        title: locText(tb.loc),
        onclick: () => this.switchTab(i),
        onauxclick: (e) => { if (e.button === 1) this.closeTab(i); },
      }, icon(remote ? 'cloud' : tb.loc.path === '' ? 'computer' : 'folder'), el('span', { class: 'lbl', text: name }), x));
    });
    this.tabsEl.append(el('button', { class: 'tab-add', title: t('pane.newTab'), onclick: () => this.newTab() }, icon('plus')));
  }

  newTab(loc = this.loc) {
    this.tabs.push({ loc, back: [], fwd: [] });
    this.switchTab(this.tabs.length - 1);
  }

  closeTab(i) {
    if (this.tabs.length <= 1) return;
    this.tabs.splice(i, 1);
    if (this.tabIndex >= this.tabs.length) this.tabIndex = this.tabs.length - 1;
    else if (i < this.tabIndex) this.tabIndex--;
    this.load(this.loc);
  }

  switchTab(i) {
    this.tabIndex = i;
    this.load(this.loc);
  }

  // ---------- 路徑列 ----------
  renderPath() {
    if (this.editingPath && this.pathEl.querySelector('.path-input')) return;
    clear(this.pathEl);
    const tb = this.tab;
    const btn = (ic, title, fn, dis) => el('button', { class: 'ibtn', title, onclick: fn, disabled: dis }, icon(ic));
    this.pathEl.append(
      btn('back', t('pane.back'), () => this.goBack(), !tb.back.length),
      btn('fwd', t('pane.forward'), () => this.goForward(), !tb.fwd.length),
      btn('up', t('pane.up'), () => this.goUp(), !this.listing?.parent),
    );
    if (this.editingPath) {
      const input = el('input', { class: 'path-input', value: this.isComputer ? '' : locText(this.loc), spellcheck: 'false' });
      const done = async (go) => {
        if (!this.editingPath) return;
        this.editingPath = false;
        input.classList.remove('path-input');
        if (go && input.value.trim()) {
          try {
            const r = await this.app.api('resolve_path', { input: input.value });
            await this.navigate(r.loc);
          } catch (e) {
            toast(errText(e), 'bad');
            this.renderPath();
          }
        } else this.renderPath();
      };
      input.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') { e.preventDefault(); done(true); }
        if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); done(false); this.listEl.focus(); }
      });
      input.addEventListener('blur', () => done(false));
      this.pathEl.append(input);
      setTimeout(() => { input.focus(); input.select(); }, 0);
    } else {
      const crumbs = el('div', { class: 'crumbs', title: t('pane.editPath'), onclick: (e) => { if (e.target === crumbs) this.editPath(); } });
      for (const [i, c] of this.crumbs().entries()) {
        if (i) crumbs.append(el('span', { class: 'crumb-sep' }, icon('chev')));
        crumbs.append(el('span', { class: 'crumb', text: c.label, onclick: () => this.navigate(c.loc) }));
      }
      this.pathEl.append(crumbs);
      // 路徑太長時讓最後幾層（最重要的部分）看得到。
      requestAnimationFrame(() => { crumbs.scrollLeft = crumbs.scrollWidth; });
    }
    this.pathEl.append(btn('refresh', t('pane.refresh'), () => this.refresh()));
  }

  crumbs() {
    if (this.loc.fs === 'remote') {
      // 帳號 › 資料夾 › 資料夾
      const { remote, path } = this.loc;
      const out = [{ label: remote, loc: { fs: 'remote', remote, path: '' } }];
      let cur = '';
      for (const part of path.split('/').filter(Boolean)) {
        cur = cur ? `${cur}/${part}` : part;
        out.push({ label: part, loc: { fs: 'remote', remote, path: cur } });
      }
      return out;
    }
    const out = [{ label: t('computer'), loc: { fs: 'local', path: '' } }];
    if (this.isComputer) return out;
    const p = this.loc.path;
    const sep = this.app.sep;
    if (sep === '\\') {
      // C:\a\b → C:\ , C:\a , C:\a\b ；\\server\share\x 也一樣
      let root, rest;
      if (p.startsWith('\\\\')) {
        const parts = p.slice(2).split('\\');
        root = `\\\\${parts[0]}\\${parts[1] || ''}\\`;
        rest = parts.slice(2).filter(Boolean);
      } else {
        root = p.slice(0, 3);
        rest = p.slice(3).split('\\').filter(Boolean);
      }
      out.push({ label: root.replace(/\\$/, ''), loc: { fs: 'local', path: root } });
      let cur = root;
      for (const part of rest) {
        cur = cur.endsWith('\\') ? cur + part : `${cur}\\${part}`;
        out.push({ label: part, loc: { fs: 'local', path: cur } });
      }
    } else {
      out.push({ label: '/', loc: { fs: 'local', path: '/' } });
      let cur = '';
      for (const part of p.split('/').filter(Boolean)) {
        cur += `/${part}`;
        out.push({ label: part, loc: { fs: 'local', path: cur } });
      }
    }
    return out;
  }

  editPath() {
    this.editingPath = true;
    this.renderPath();
  }

  // ---------- 工具列 ----------
  renderTools() {
    clear(this.toolBtns);
    this.filterEl.placeholder = t('pane.filter');
    if (this.filterEl.value !== this.filter) this.filterEl.value = this.filter;
    const other = this.id === 'left' ? 'fwd' : 'back';
    const comp = this.isComputer;
    const inBin = !!this.listing?.in_recycle;
    const hasSel = this.sel.size > 0;
    const b = (ic, label, fn, dis = false, cls = '') =>
      el('button', { class: `tbtn ${cls}`, title: label, onclick: fn, disabled: dis }, icon(ic), el('span', { class: 't', text: label }));
    const fav = this.app.isFavorite(this.loc);
    this.toolBtns.append(
      b('newfolder', t('pane.newFolder'), () => this.newFolder(), comp),
      b('rename', t('pane.rename'), () => this.rename(), comp || this.sel.size !== 1),
      inBin
        ? b('restore', t('pane.restore'), () => this.restore(), !hasSel, 'primary')
        : b('recycle', t('pane.recycle'), () => this.recycle(), comp || !hasSel),
      el('div', { class: 'tools-sep' }),
      b(other, t('pane.copyTo'), () => this.transferToOther('copy'), comp || !hasSel),
      b('move', t('pane.moveTo'), () => this.transferToOther('move'), comp || !hasSel),
      el('div', { class: 'tools-grow' }),
      el('button', {
        class: `ibtn${fav ? ' on' : ''}`, title: fav ? t('pane.unfavorite') : t('pane.favorite'),
        disabled: comp, onclick: () => this.app.toggleFavorite(this.loc),
      }, icon('star', fav ? 'fill' : '')),
    );
  }

  renderBanner() {
    const msgs = [];
    if (this.listing?.in_recycle) msgs.push(t('pane.inRecycle'));
    for (const w of this.listing?.warnings || []) msgs.push(w);
    this.bannerEl.hidden = !msgs.length;
    clear(this.bannerEl);
    if (msgs.length) this.bannerEl.append(icon('info'), el('div', {}, ...msgs.map((m) => el('div', { text: m }))));
  }

  renderHead() {
    clear(this.headEl);
    const col = (key, label, cls = '') => {
      const active = this.sort.key === key;
      return el('div', { class: `${cls} col-${key}`, onclick: () => this.setSort(key) },
        el('span', { text: label }), active ? icon(this.sort.dir > 0 ? 'chevdown' : 'up', 'arrow') : null);
    };
    this.headEl.append(col('name', t('col.name')), col('size', t('col.size'), 'r'), col('mtime', t('col.mtime')), col('type', t('col.type')));
  }

  setSort(key) {
    if (this.sort.key === key) this.sort.dir = -this.sort.dir;
    else this.sort = { key, dir: key === 'name' || key === 'type' ? 1 : -1 };
    this.renderHead();
    this.applyView();
  }

  // ---------- 載入 ----------
  async load(loc) {
    this.loading = true;
    this.error = null;
    // 雲端列目錄可能要幾秒：超過一下下就顯示讀取中的細條。
    clearTimeout(this.loadingTimer);
    this.loadingTimer = setTimeout(() => { if (this.loading) this.root.classList.add('loading'); }, 200);
    // 正在前往的位置：背景重新整理要載入「要去的地方」，不能把正在進行的切換蓋回舊位置。
    this.loadingLoc = loc;
    const token = (this.loadToken = (this.loadToken || 0) + 1);
    try {
      const listing = await this.app.api('list', { loc }, { quiet: true });
      if (token !== this.loadToken) return;
      this.listing = listing;
      this.tab.loc = listing.loc;
    } catch (e) {
      if (token !== this.loadToken) return;
      this.loading = false;
      this.loadingLoc = null;
      this.root.classList.remove('loading');
      throw e;
    }
    this.loading = false;
    this.loadingLoc = null;
    this.root.classList.remove('loading');
    this.applyView({ keepScroll: false });
    this.renderTabs();
    this.renderPath();
    this.renderTools();
    this.renderBanner();
    this.app.onPaneMoved(this);
  }

  async navigate(loc, { push = true } = {}) {
    const prev = this.loc;
    try {
      this.sel.clear();
      this.cursor = -1;
      this.anchor = -1;
      this.filter = '';
      await this.load(loc);
      if (push && !sameLoc(prev, this.loc)) {
        this.tab.back.push(prev);
        this.tab.fwd = [];
        this.renderPath();
      }
      this.listEl.scrollTop = 0;
      if (this.view.length) this.setCursor(0, false);
    } catch (e) {
      toast(errText(e), 'bad');
      this.tab.loc = prev;
    }
  }

  async refresh() {
    const keep = new Set([...this.sel].map((i) => this.view[i]?.name).filter(Boolean));
    const cursorName = this.view[this.cursor]?.name;
    const top = this.listEl.scrollTop;
    const target = this.loadingLoc || this.loc;
    try {
      await this.load(target);
    } catch (e) {
      // 資料夾不見了（被搬走或碟拔掉）：往上找一層還在的。
      let p = this.listing?.parent;
      while (p) {
        try { await this.load(p); break; } catch { p = null; }
      }
      if (!p) { try { await this.load({ fs: 'local', path: '' }); } catch { /* 留在原地 */ } }
      return;
    }
    this.sel = new Set(this.view.map((e, i) => (keep.has(e.name) ? i : -1)).filter((i) => i >= 0));
    const ci = this.view.findIndex((e) => e.name === cursorName);
    this.cursor = ci;
    this.listEl.scrollTop = top;
    this.renderRows();
    this.renderStatus();
    this.renderTools();
  }

  goBack() {
    const tb = this.tab;
    if (!tb.back.length) return;
    tb.fwd.push(this.loc);
    this.navigate(tb.back.pop(), { push: false });
  }

  goForward() {
    const tb = this.tab;
    if (!tb.fwd.length) return;
    tb.back.push(this.loc);
    this.navigate(tb.fwd.pop(), { push: false });
  }

  async goUp() {
    const parent = this.listing?.parent;
    if (!parent) return;
    const childName = this.isComputer ? null : this.loc.path.split(/[\\/]/).filter(Boolean).pop();
    const cameFrom = this.loc;
    await this.navigate(parent);
    // 選到剛剛那個資料夾
    const i = this.view.findIndex((e) => (e.target ? sameLoc({ fs: 'local', path: e.target }, cameFrom) : e.name === childName));
    if (i >= 0) this.setCursor(i, true);
  }

  // ---------- 清單 ----------
  applyView({ keepScroll = true } = {}) {
    const entries = this.listing?.entries || [];
    const f = this.filter.trim().toLowerCase();
    let v = f ? entries.filter((e) => e.name.toLowerCase().includes(f)) : entries.slice();
    const { key, dir } = this.sort;
    const typeOf = (e) => (e.kind === 'dir' ? '' : extOf(e.name));
    v.sort((a, b) => {
      const ad = a.kind === 'dir' ? 0 : 1;
      const bd = b.kind === 'dir' ? 0 : 1;
      if (ad !== bd) return ad - bd;
      let c = 0;
      if (key === 'size') c = (a.size ?? -1) - (b.size ?? -1);
      else if (key === 'mtime') c = (a.mtime ?? 0) - (b.mtime ?? 0);
      else if (key === 'type') c = naturalCompare(typeOf(a), typeOf(b));
      if (c === 0) c = naturalCompare(a.name, b.name) * (key === 'name' ? 1 : dir);
      return c * dir;
    });
    if (this.isComputer) v = entries.slice();
    const selNames = new Set([...this.sel].map((i) => this.view[i]?.name));
    this.view = v;
    this.sel = new Set(v.map((e, i) => (selNames.has(e.name) ? i : -1)).filter((i) => i >= 0));
    if (!keepScroll) this.listEl.scrollTop = 0;
    this.renderRows();
    this.renderStatus();
  }

  scheduleRows() {
    if (this.rowsPending) return;
    this.rowsPending = true;
    requestAnimationFrame(() => { this.rowsPending = false; this.renderRows(); });
  }

  renderRows() {
    const list = this.listEl;
    const n = this.view.length;
    this.spacerEl.style.height = `${n * ROW}px`;
    clear(this.spacerEl);
    if (this.loading && !this.listing) {
      this.spacerEl.append(el('div', { class: 'list-empty', text: t('pane.loading') }));
      return;
    }
    if (!n) {
      this.spacerEl.append(el('div', { class: 'list-empty', text: this.filter ? '—' : t('pane.empty') }));
      return;
    }
    const first = Math.max(0, Math.floor(list.scrollTop / ROW) - 8);
    const last = Math.min(n, Math.ceil((list.scrollTop + list.clientHeight) / ROW) + 8);
    const cut = this.app.clipboard?.op === 'move' && sameLoc(this.app.clipboard.from, this.loc) ? new Set(this.app.clipboard.names) : null;
    for (let i = first; i < last; i++) {
      const e = this.view[i];
      const k = kindInfo(e);
      const cls = ['row'];
      if (this.sel.has(i)) cls.push('sel');
      if (i === this.cursor) cls.push('cursor');
      if (e.hidden) cls.push('hidden-item');
      if (e.bad_name) cls.push('bad');
      if (cut?.has(e.name)) cls.push('cut');
      const sizeText = e.target && e.total ? `${fmtSize(e.free)} / ${fmtSize(e.total)}` : fmtSize(e.size);
      const row = el('div', {
        class: cls.join(' '),
        style: { transform: `translateY(${i * ROW}px)` },
        dataset: { i: String(i) },
        draggable: !e.bad_name && !e.target ? 'true' : null,
        title: e.bad_name ? t('pane.badName') : null,
      },
      el('div', { class: 'nm' }, icon(k.icon, k.cls), el('span', { text: e.name })),
      el('div', { class: 'r col-size', text: sizeText }),
      el('div', { class: 'm col-mtime', text: fmtTime(e.mtime) }),
      el('div', { class: 'm col-type', text: k.type }));
      this.spacerEl.append(row);
    }
  }

  renderStatus() {
    clear(this.statusEl);
    const n = this.view.length;
    const parts = [el('span', { text: t('pane.status', { n }) })];
    if (this.sel.size) {
      let size = 0;
      for (const i of this.sel) size += this.view[i]?.size || 0;
      parts.push(el('span', { text: t('pane.statusSel', { n: this.sel.size, size: fmtSize(size) }) }));
    }
    parts.push(el('span', { class: 'grow' }));
    if (this.listing?.free !== null && this.listing?.free !== undefined) parts.push(el('span', { text: t('pane.free', { free: fmtSize(this.listing.free) }) }));
    this.statusEl.append(...parts);
  }

  // ---------- 選取 ----------
  rowIndexAt(target) {
    const r = target.closest?.('.row');
    return r ? Number(r.dataset.i) : -1;
  }

  setCursor(i, select = true, { extend = false, toggle = false } = {}) {
    const n = this.view.length;
    if (!n) return;
    i = Math.max(0, Math.min(n - 1, i));
    if (extend && this.anchor >= 0) {
      this.sel = new Set();
      const [a, b] = this.anchor < i ? [this.anchor, i] : [i, this.anchor];
      for (let k = a; k <= b; k++) this.sel.add(k);
    } else if (toggle) {
      if (this.sel.has(i)) this.sel.delete(i); else this.sel.add(i);
      this.anchor = i;
    } else if (select) {
      this.sel = new Set([i]);
      this.anchor = i;
    }
    this.cursor = i;
    const top = i * ROW;
    const lst = this.listEl;
    if (top < lst.scrollTop) lst.scrollTop = top;
    else if (top + ROW > lst.scrollTop + lst.clientHeight) lst.scrollTop = top + ROW - lst.clientHeight;
    this.renderRows();
    this.renderStatus();
    this.renderTools();
  }

  selectAll() {
    this.sel = new Set(this.view.map((_, i) => i));
    this.renderRows();
    this.renderStatus();
    this.renderTools();
  }

  selectedEntries() {
    return [...this.sel].sort((a, b) => a - b).map((i) => this.view[i]).filter((e) => e && !e.bad_name);
  }

  entryLoc(e) {
    return e.target ? { fs: 'local', path: e.target } : joinLoc(this.loc, e.name, this.app.sep);
  }

  selectedLocs() {
    return this.selectedEntries().map((e) => this.entryLoc(e));
  }

  selectNames(names) {
    const set = new Set(names);
    this.sel = new Set(this.view.map((e, i) => (set.has(e.name) ? i : -1)).filter((i) => i >= 0));
    if (this.sel.size) this.cursor = Math.min(...this.sel);
    this.renderRows();
    this.renderStatus();
    this.renderTools();
  }

  // ---------- 滑鼠 ----------
  onListMouseDown(e) {
    this.app.setActive(this);
    const i = this.rowIndexAt(e.target);
    if (i < 0) {
      if (e.button === 0 && !e.ctrlKey && !e.shiftKey) { this.sel.clear(); this.renderRows(); this.renderStatus(); this.renderTools(); }
      return;
    }
    if (e.button === 2) {
      if (!this.sel.has(i)) this.setCursor(i);
      return;
    }
    if (e.button !== 0) return;
    if (e.shiftKey) this.setCursor(i, true, { extend: true });
    else if (e.ctrlKey || e.metaKey) this.setCursor(i, true, { toggle: true });
    else if (!this.sel.has(i)) this.setCursor(i);
    else {
      // 點在已選取的項目上：放開時才改成單選（讓拖曳多個項目可行）。
      const up = (ev) => {
        this.listEl.removeEventListener('mouseup', up);
        if (this.rowIndexAt(ev.target) === i && !drag) this.setCursor(i);
      };
      this.listEl.addEventListener('mouseup', up);
    }
  }

  onDblClick(e) {
    const i = this.rowIndexAt(e.target);
    if (i >= 0) this.openEntry(this.view[i]);
  }

  async openEntry(entry) {
    if (!entry || entry.bad_name) return;
    if (entry.kind === 'dir' || entry.target) {
      await this.navigate(this.entryLoc(entry));
    } else {
      const r = await this.app.api('open', { loc: this.entryLoc(entry) });
      if (r?.job) toast(t('pane.openingCloud'));
    }
  }

  onContextMenu(e) {
    e.preventDefault();
    const i = this.rowIndexAt(e.target);
    const entries = i >= 0 ? this.selectedEntries() : [];
    const one = entries.length === 1 ? entries[0] : null;
    const comp = this.isComputer;
    const inBin = !!this.listing?.in_recycle;
    const hasClip = !!this.app.clipboard?.locs?.length;
    const items = [];
    if (one) items.push({ icon: one.kind === 'dir' || one.target ? 'folder' : 'file', label: t('menu.open'), run: () => this.openEntry(one) });
    if (one && (one.kind === 'dir' || one.target)) items.push({ icon: 'panes', label: t('menu.openOtherPane'), run: () => this.app.other(this).navigate(this.entryLoc(one)) });
    const remote = this.loc.fs === 'remote';
    if (entries.length && !comp) {
      if (!remote) items.push({ icon: 'search', label: t('menu.reveal'), run: () => this.app.api('reveal', { loc: this.entryLoc(entries[0]) }) });
      if (remote && one && !inBin) items.push({ icon: 'link', label: t('menu.shareLink'), run: () => this.shareLink(one) });
      if (remote && one && !inBin) {
        const acct = (this.app.places.accounts || []).find((a) => a.name === this.loc.remote);
        const pk = pikpakMenuItem(this.app, this.entryLoc(one), one, acct?.kind);
        if (pk) items.push(pk);
      }
      items.push('-');
      items.push({ icon: 'copy', label: t('menu.copyOther'), run: () => this.transferToOther('copy') });
      items.push({ icon: 'move', label: t('menu.moveOther'), run: () => this.transferToOther('move') });
      items.push({ icon: 'copy', label: t('menu.copy'), run: () => this.app.setClipboard('copy', this) });
      items.push({ icon: 'move', label: t('menu.cut'), run: () => this.app.setClipboard('move', this) });
    }
    if (!comp) items.push({ icon: 'download', label: t('menu.paste'), disabled: !hasClip, run: () => this.app.paste(this) });
    if (!comp) items.push('-');
    if (one && !comp) items.push({ icon: 'rename', label: t('menu.rename'), run: () => this.rename() });
    if (entries.length && !comp) {
      items.push(inBin
        ? { icon: 'restore', label: t('menu.restore'), run: () => this.restore() }
        : { icon: 'recycle', label: t('menu.recycle'), run: () => this.recycle() });
    }
    if (!comp) items.push({ icon: 'newfolder', label: t('menu.newFolder'), run: () => this.newFolder() });
    if (one && one.kind === 'dir') items.push({ icon: 'star', label: t('menu.favorite'), run: () => this.app.toggleFavorite(this.entryLoc(one), true) });
    if (!comp && !one) items.push({ icon: 'sync', label: t('menu.syncWithOther'), run: () => this.app.newPairFromPanes() });
    showMenu(e.clientX, e.clientY, items);
  }

  // ---------- 拖放 ----------
  onDragStart(e) {
    const i = this.rowIndexAt(e.target);
    if (i < 0 || this.isComputer) { e.preventDefault(); return; }
    if (!this.sel.has(i)) this.setCursor(i);
    const locs = this.selectedLocs();
    if (!locs.length) { e.preventDefault(); return; }
    drag = { pane: this, locs, from: this.loc, volume: this.listing?.volume || null };
    e.dataTransfer.effectAllowed = 'copyMove';
    e.dataTransfer.setData('application/x-mcm', JSON.stringify(locs));
    e.dataTransfer.setData('text/plain', locs.map(locText).join('\n'));
  }

  dropTarget(e) {
    if (!drag || this.isComputer) return null;
    const i = this.rowIndexAt(e.target);
    const entry = i >= 0 ? this.view[i] : null;
    if (entry && entry.kind === 'dir') {
      const loc = this.entryLoc(entry);
      if (!drag.locs.some((l) => sameLoc(l, loc))) return { loc, row: i };
    }
    if (drag.pane === this && sameLoc(drag.from, this.loc)) return null;
    return { loc: this.loc, row: -1 };
  }

  /** 這次放下去會做什麼。 */
  opFor(e) {
    return dragOp(e, drag?.volume, this.listing?.volume || null, this.app.settings?.drag_mode || 'explorer');
  }

  onDragOver(e) {
    const tgt = this.dropTarget(e);
    this.clearDrop();
    if (!tgt) { hideDragLabel(); return; }
    e.preventDefault();
    const op = this.opFor(e);
    e.dataTransfer.dropEffect = op;
    if (tgt.row >= 0) this.spacerEl.querySelector(`.row[data-i="${tgt.row}"]`)?.classList.add('drop');
    else this.listEl.classList.add('drop');
    const name = tgt.row >= 0 ? this.view[tgt.row].name : (this.loc.path.split(/[\\/]/).filter(Boolean).pop() || (this.loc.fs === 'remote' ? this.loc.remote : this.loc.path));
    const lab = dragLabel();
    lab.textContent = t(op === 'move' ? 'drag.moveTo' : 'drag.copyTo', { name });
    lab.dataset.op = op;
    lab.style.left = `${e.clientX + 16}px`;
    lab.style.top = `${e.clientY + 18}px`;
    lab.hidden = false;
  }

  clearDrop() {
    this.listEl.classList.remove('drop');
    for (const r of this.spacerEl.querySelectorAll('.row.drop')) r.classList.remove('drop');
  }

  onDrop(e) {
    const tgt = this.dropTarget(e);
    this.clearDrop();
    hideDragLabel();
    if (!tgt || !drag) return;
    e.preventDefault();
    const op = this.opFor(e);
    const locs = drag.locs;
    drag = null;
    this.app.transfer(op, locs, tgt.loc);
  }

  // ---------- 鍵盤 ----------
  onKey(e) {
    const k = e.key;
    const ctrl = e.ctrlKey || e.metaKey;
    const page = Math.max(1, Math.floor(this.listEl.clientHeight / ROW) - 1);
    const move = (i) => { e.preventDefault(); this.setCursor(i, true, { extend: e.shiftKey }); };
    if (k === 'ArrowDown') return move(this.cursor + 1);
    if (k === 'ArrowUp' && !e.altKey) return move(this.cursor - 1);
    if (k === 'PageDown') return move(this.cursor + page);
    if (k === 'PageUp') return move(this.cursor - page);
    if (k === 'Home') return move(0);
    if (k === 'End') return move(this.view.length - 1);
    if (k === ' ' && ctrl) { e.preventDefault(); return this.setCursor(this.cursor, true, { toggle: true }); }
    if (k === 'Enter') { e.preventDefault(); return this.openEntry(this.view[this.cursor]); }
    if (k === 'Backspace' || (k === 'ArrowUp' && e.altKey)) { e.preventDefault(); return this.goUp(); }
    if (k === 'ArrowLeft' && e.altKey) { e.preventDefault(); return this.goBack(); }
    if (k === 'ArrowRight' && e.altKey) { e.preventDefault(); return this.goForward(); }
    if (k === 'F2') { e.preventDefault(); return this.rename(); }
    if (k === 'Delete') { e.preventDefault(); return this.listing?.in_recycle ? this.restore() : this.recycle(); }
    if (k === 'F5') { e.preventDefault(); return this.refresh(); }
    if ((k === 'l' || k === 'L') && ctrl) { e.preventDefault(); return this.editPath(); }
    if (k === 'F4') { e.preventDefault(); return this.editPath(); }
    if ((k === 'a' || k === 'A') && ctrl) { e.preventDefault(); return this.selectAll(); }
    if ((k === 'N' || k === 'n') && ctrl && e.shiftKey) { e.preventDefault(); return this.newFolder(); }
    if ((k === 'c' || k === 'C') && ctrl) { e.preventDefault(); return this.app.setClipboard('copy', this); }
    if ((k === 'x' || k === 'X') && ctrl) { e.preventDefault(); return this.app.setClipboard('move', this); }
    if ((k === 'v' || k === 'V') && ctrl) { e.preventDefault(); return this.app.paste(this); }
    if (k === 'Tab') { e.preventDefault(); return this.app.other(this).focus(); }
    if (k.length === 1 && !ctrl && !e.altKey) {
      // 打字跳到名字開頭相符的項目
      const now = Date.now();
      this.typeahead.text = now - this.typeahead.at > 800 ? k : this.typeahead.text + k;
      this.typeahead.at = now;
      const q = this.typeahead.text.toLowerCase();
      const i = this.view.findIndex((x) => x.name.toLowerCase().startsWith(q));
      if (i >= 0) this.setCursor(i);
    }
  }

  focus() {
    this.app.setActive(this);
    this.listEl.focus();
    if (this.cursor < 0 && this.view.length) this.setCursor(0);
  }

  // ---------- 動作 ----------
  async newFolder() {
    if (this.isComputer) return;
    const name = await promptDialog({ title: t('dlg.newFolderTitle'), label: t('dlg.newFolderLabel'), value: t('dlg.newFolderDefault') });
    if (!name) return;
    try {
      const r = await this.app.api('mkdir', { loc: this.loc, name });
      await this.refresh();
      const created = r.loc.path.split(/[\\/]/).pop();
      this.selectNames([created]);
    } catch (e) { /* api 已經提示 */ }
  }

  async rename() {
    const [e] = this.selectedEntries();
    if (!e || this.sel.size !== 1 || this.isComputer) return;
    const name = await promptDialog({ title: t('dlg.renameTitle'), label: e.name, value: e.name, selectStem: e.kind !== 'dir' });
    if (!name || name === e.name) return;
    try {
      await this.app.api('rename', { loc: this.entryLoc(e), new_name: name });
      await this.refresh();
      this.selectNames([name]);
    } catch (err) { /* api 已經提示 */ }
  }

  async recycle() {
    const locs = this.selectedLocs();
    if (!locs.length || this.isComputer) return;
    if (!(await this.app.confirmRecycle(locs.length))) return;
    this.app.startJob({ op: 'recycle', sources: locs });
  }

  restore() {
    const locs = this.selectedLocs();
    if (!locs.length) return;
    this.app.startJob({ op: 'restore', sources: locs });
  }

  async shareLink(entry) {
    try {
      const r = await this.app.api('share_link', { loc: this.entryLoc(entry) });
      try { await navigator.clipboard.writeText(r.url); } catch { /* 剪貼簿不能用時至少顯示出來 */ }
      toast(t('pane.linkCopied', { url: r.url }), 'ok');
    } catch (e) { /* 已經提示 */ }
  }

  transferToOther(op) {
    const locs = this.selectedLocs();
    if (!locs.length) { toast(t('dlg.noSelection')); return; }
    const dest = this.app.other(this).loc;
    this.app.transfer(op, locs, dest);
  }
}
