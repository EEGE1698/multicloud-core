// 對話框、右鍵選單、提示訊息。

import { el, icon, clear, fmtSize, fmtTime } from './util.js';
import { t } from './i18n.js';

const overlay = () => document.getElementById('overlay');
let openCount = 0;

export function dialogOpen() {
  return openCount > 0;
}

/** 開一個對話框。`build(close)` 回傳內容節點；`close(value)` 關閉並讓 promise 回傳 value。 */
export function modal(build, { wide = false, dismissValue = null, onOpen = null } = {}) {
  return new Promise((resolve) => {
    const ov = overlay();
    let done = false;
    const close = (v) => {
      if (done) return;
      done = true;
      openCount--;
      box.remove();
      if (!ov.children.length) ov.hidden = true;
      document.removeEventListener('keydown', onKey, true);
      resolve(v);
    };
    const onKey = (e) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        close(dismissValue);
      }
    };
    const box = el('div', { class: `dialog${wide ? ' wide' : ''}`, role: 'dialog', 'aria-modal': 'true' });
    box.append(build(close));
    if (onOpen) onOpen();
    ov.append(box);
    ov.hidden = false;
    openCount++;
    document.addEventListener('keydown', onKey, true);
    setTimeout(() => {
      const f = box.querySelector('[autofocus]') || box.querySelector('input, textarea, select, .btn.primary');
      if (f) {
        f.focus();
        if (f.select && f.dataset.selectStem) {
          const v = f.value;
          const i = v.lastIndexOf('.');
          f.setSelectionRange(0, i > 0 ? i : v.length);
        } else if (f.select) f.select();
      }
    }, 0);
  });
}

export function confirmDialog({ title, body, ok = t('dlg.ok'), cancel = t('dlg.cancel'), danger = false, extra = null }) {
  return modal((close) => {
    const extraBox = extra ? extra() : null;
    return el('div', {},
      el('div', { class: 'dlg-h', text: title }),
      el('div', { class: 'dlg-b' }, body instanceof Node ? body : el('p', { text: body }), extraBox?.node || null),
      el('div', { class: 'dlg-f' },
        el('button', { class: 'btn', onclick: () => close(false), text: cancel }),
        el('button', { class: `btn primary${danger ? ' danger' : ''}`, onclick: () => close(extraBox ? extraBox.value() : true), text: ok }),
      ),
    );
  }, { dismissValue: false });
}

export function promptDialog({ title, label, value = '', selectStem = false, validate = null }) {
  return modal((close) => {
    const input = el('input', { type: 'text', value, autofocus: true, spellcheck: 'false', dataset: selectStem ? { selectStem: '1' } : {} });
    const err = el('div', { class: 'note', style: { color: 'var(--danger)', minHeight: '18px' } });
    const submit = () => {
      const v = input.value.trim();
      if (!v) return;
      const m = validate ? validate(v) : null;
      if (m) { err.textContent = m; return; }
      close(v);
    };
    input.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); submit(); } });
    return el('div', {},
      el('div', { class: 'dlg-h', text: title }),
      el('div', { class: 'dlg-b' }, el('label', { class: 'field' }, el('span', { text: label }), input), err),
      el('div', { class: 'dlg-f' },
        el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.cancel') }),
        el('button', { class: 'btn primary', onclick: submit, text: t('dlg.ok') }),
      ),
    );
  });
}

/** 「目的地已經有同名」：回傳 {choice, apply_all}，按 Esc 等於取消整個工作。 */
export function conflictDialog(q) {
  return modal((close) => {
    const all = el('input', { type: 'checkbox' });
    const ver = (title, s, isDir) => el('div', {},
      el('b', { text: title }),
      isDir ? el('span', { text: t('conflict.folder') }) : null,
      s ? el('span', { text: fmtSize(s.size) }) : null,
      s ? el('span', { text: fmtTime(s.mtime) }) : null,
    );
    const choose = (choice) => close({ choice, apply_all: all.checked });
    const why = q.dst_is_dir ? t('conflict.whyDir') : t('conflict.whySelf');
    return el('div', {},
      el('div', { class: 'dlg-h', text: t('conflict.title', { name: q.name }) }),
      el('div', { class: 'dlg-b' },
        el('div', { class: 'note', text: q.path, style: { wordBreak: 'break-all', userSelect: 'text' } }),
        el('div', { class: 'cmp' }, ver(t('conflict.new'), q.src, false), ver(t('conflict.old'), q.dst, q.dst_is_dir)),
        q.can_replace ? null : el('p', { class: 'note', text: t('conflict.cannotReplace', { why }) }),
        el('label', { class: 'check' }, all, t('conflict.applyAll')),
      ),
      el('div', { class: 'dlg-f' },
        el('button', { class: 'btn danger', onclick: () => close({ choice: 'cancel', apply_all: false }), text: t('conflict.cancel') }),
        el('button', { class: 'btn', onclick: () => choose('skip'), text: t('conflict.skip') }),
        q.can_replace ? el('button', { class: 'btn', onclick: () => choose('replace'), text: t('conflict.replace') }) : null,
        el('button', { class: 'btn primary', onclick: () => choose('keep_both'), text: t('conflict.keepBoth') }),
      ),
    );
  }, { dismissValue: { choice: 'cancel', apply_all: false } });
}

// ---------- 右鍵選單 ----------
let menuClose = null;
export function showMenu(x, y, items) {
  hideMenu();
  const m = document.getElementById('menu');
  clear(m);
  for (const it of items) {
    if (!it) continue;
    if (it === '-') { m.append(el('div', { class: 'msep' })); continue; }
    m.append(el('div', {
      class: `mi${it.disabled ? ' dis' : ''}`,
      onclick: () => { hideMenu(); it.run(); },
    }, it.icon ? icon(it.icon) : el('span', { style: { width: '16px' } }), it.label));
  }
  m.hidden = false;
  const r = m.getBoundingClientRect();
  m.style.left = `${Math.min(x, innerWidth - r.width - 6)}px`;
  m.style.top = `${Math.min(y, innerHeight - r.height - 6)}px`;
  const away = (e) => { if (!m.contains(e.target)) hideMenu(); };
  const esc = (e) => { if (e.key === 'Escape') hideMenu(); };
  setTimeout(() => {
    document.addEventListener('mousedown', away, true);
    document.addEventListener('keydown', esc, true);
  }, 0);
  menuClose = () => {
    document.removeEventListener('mousedown', away, true);
    document.removeEventListener('keydown', esc, true);
  };
}

export function hideMenu() {
  const m = document.getElementById('menu');
  if (m) m.hidden = true;
  if (menuClose) { menuClose(); menuClose = null; }
}

// ---------- 提示訊息 ----------
export function toast(msg, kind = '') {
  const box = document.getElementById('toasts');
  while (box.children.length >= 3) box.firstChild.remove();
  const n = el('div', { class: `toast ${kind}` }, icon(kind === 'bad' ? 'error' : kind === 'ok' ? 'check' : 'info'), el('span', { text: msg }));
  box.append(n);
  setTimeout(() => n.remove(), kind === 'bad' ? 7000 : 3500);
}
