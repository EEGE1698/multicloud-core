// 雲端帳號：新增帳號對話框（選服務 → 填資料 → 登入）、rclone 下載、帳號右鍵選單。

import { call, on, off } from './api.js';
import { t, isEnglish } from './i18n.js';
import { el, icon, clear, fmtSize, errText } from './util.js';
import { modal, confirmDialog, showMenu, toast } from './dialogs.js';

/** 服務的代表色（側欄小圓點、選服務的卡片）。 */
const COLORS = {
  gdrive: '#1a73e8', onedrive: '#0a64d8', dropbox: '#0061fe', pikpak: '#3b6cf6', mega: '#d9272e',
  baidu: '#2468f2', webdav: '#6b7280', sftp: '#4b5563', ftp: '#4b5563', other: '#6b7280',
};

const INITIALS = {
  gdrive: 'G', onedrive: 'O', dropbox: 'D', pikpak: 'P', mega: 'M', baidu: '百', webdav: 'W', sftp: 'S', ftp: 'F', other: '…',
};

export function serviceBadge(service) {
  return el('span', { class: 'svc', style: { background: COLORS[service] || COLORS.other }, text: INITIALS[service] || '…' });
}

const lab = (o, key = 'label') => (isEnglish() ? o[`${key}_en`] : o[key]) || o[key];

/** 從服務名稱產生預設帳號名稱（不跟現有的重複）。 */
function defaultName(svc, existing) {
  const base = { gdrive: 'GoogleDrive', onedrive: 'OneDrive', dropbox: 'Dropbox', pikpak: 'PikPak', mega: 'MEGA', baidu: 'Baidu', webdav: 'WebDAV', sftp: 'SFTP', ftp: 'FTP', other: 'Cloud' }[svc.id] || 'Cloud';
  if (!existing.includes(base)) return base;
  for (let i = 2; ; i++) if (!existing.includes(`${base}${i}`)) return `${base}${i}`;
}

/** 等一個背景工作結束；途中把每次的狀態交給 onView。回傳最後的狀態。 */
function watchJob(id, onView) {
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
    // 事件可能比註冊早到：補查一次。
    call('jobs').then((r) => handler({ jobs: r.jobs })).catch(() => {});
  });
}

/** 訊息裡的網址做成可以按的連結（登入網址）。 */
function linkify(text, app) {
  const m = /(https?:\/\/\S+)/.exec(text || '');
  if (!m) return el('span', { text: text || '' });
  const url = m[1];
  return el('span', {},
    text.slice(0, m.index),
    el('a', { href: '#', text: url, onclick: (e) => { e.preventDefault(); app.api('open_url', { url }).catch(() => {}); } }),
    text.slice(m.index + url.length));
}

export async function openAddAccount(app) {
  let services = [];
  let status = { found: false };
  try {
    [services, status] = await Promise.all([
      call('services').then((r) => r.services),
      call('rclone_status'),
    ]);
  } catch (e) {
    toast(errText(e), 'bad');
    return;
  }
  const existing = (app.places.accounts || []).map((a) => a.name);
  return modal((close) => {
    const body = el('div', { class: 'dlg-b' });
    const foot = el('div', { class: 'dlg-f' });
    const root = el('div', {}, el('div', { class: 'dlg-h', text: t('acct.title') }), body, foot);
    let busyJob = null;

    const rcloneBanner = () => {
      if (status.found) {
        return el('div', { class: 'note acct-rclone' }, icon('check'), ` ${t('acct.rcloneFound', { v: status.version || '' })} `,
          el('a', { href: '#', text: t('acct.rcloneUpdate'), onclick: (e) => { e.preventDefault(); download(); } }));
      }
      return el('div', { class: 'banner acct-missing' }, icon('warn'),
        el('div', {},
          el('div', { text: t('acct.rcloneMissing') }),
          el('div', { style: { marginTop: '6px' } },
            el('button', { class: 'btn primary', onclick: () => download(), text: t('acct.rcloneDownload') }))));
    };

    const download = async () => {
      let id;
      try {
        id = (await app.api('rclone_download')).id;
      } catch (e) { return; }
      busyJob = id;
      clear(body);
      const bar = el('i', { style: { width: '0%' } });
      const msg = el('div', { class: 'note', text: t('acct.downloading') });
      body.append(el('p', { text: t('acct.downloadingTitle') }), el('div', { class: 'bar' }, bar), msg);
      clear(foot);
      foot.append(el('button', { class: 'btn', onclick: () => app.api('job_control', { id, action: 'cancel' }).catch(() => {}), text: t('dlg.cancel') }));
      const v = await watchJob(id, (v) => {
        if (v.bytes_total) {
          bar.style.width = `${Math.round((100 * v.bytes_done) / v.bytes_total)}%`;
          msg.textContent = `${fmtSize(v.bytes_done)} / ${fmtSize(v.bytes_total)}`;
        }
      });
      busyJob = null;
      if (v.state === 'done') {
        toast(t('acct.rcloneInstalled', { v: v.result?.version || '' }), 'ok');
        status = await call('rclone_status').catch(() => status);
      } else if (v.state === 'failed') {
        toast(v.message || t('err.generic'), 'bad');
      }
      pick();
    };

    const pick = () => {
      clear(body);
      clear(foot);
      body.append(rcloneBanner());
      const grid = el('div', { class: 'svc-grid' });
      for (const s of services) {
        grid.append(el('button', {
          class: 'svc-card', disabled: !status.found, dataset: { service: s.id },
          onclick: () => form(s),
        }, serviceBadge(s.id), el('span', { text: lab(s) })));
      }
      body.append(grid);
      foot.append(el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.close') }));
    };

    const form = (s) => {
      clear(body);
      clear(foot);
      const nameInput = el('input', { type: 'text', value: defaultName(s, existing), spellcheck: 'false', dataset: { key: '__name' } });
      const inputs = {};
      const fieldNode = (f) => {
        const input = f.key === 'params'
          ? el('textarea', { spellcheck: 'false', placeholder: 'key=value' })
          : el('input', { type: f.secret ? 'password' : 'text', value: f.default || '', spellcheck: 'false', autocomplete: 'off' });
        input.dataset.key = f.key;
        inputs[f.key] = input;
        return el('label', { class: 'field' }, el('span', { text: lab(f) + (f.required ? '' : ` ${t('acct.optional')}`) }), input);
      };
      const basic = s.fields.filter((f) => !f.advanced).map(fieldNode);
      const adv = s.fields.filter((f) => f.advanced).map(fieldNode);
      body.append(
        el('div', { class: 'acct-head' }, serviceBadge(s.id), el('b', { text: lab(s) })),
        s.note ? el('p', { class: 'note', text: lab(s, 'note') }) : null,
        el('label', { class: 'field' }, el('span', { text: t('acct.name') }), nameInput),
        ...basic,
        adv.length ? el('details', { class: 'adv' }, el('summary', { text: t('acct.advanced') }), ...adv) : null,
      );
      const err = el('div', { class: 'note err-text' });
      body.append(err);
      const submit = async () => {
        const values = {};
        for (const [k, input] of Object.entries(inputs)) values[k] = input.value;
        const name = nameInput.value.trim();
        if (!name) { err.textContent = t('acct.needName'); return; }
        let id;
        try {
          id = (await call('account_add', { name, service: s.id, values })).id;
        } catch (e) { err.textContent = errText(e); return; }
        busyJob = id;
        waiting(s, name, id);
      };
      for (const input of [nameInput, ...Object.values(inputs)]) {
        if (input.tagName === 'INPUT') input.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); submit(); } });
      }
      foot.append(
        el('button', { class: 'btn', onclick: () => pick(), text: t('acct.back') }),
        el('button', { class: 'btn primary', onclick: submit, text: s.oauth ? t('acct.loginBrowser') : t('acct.login') }),
      );
      setTimeout(() => (basic.length ? Object.values(inputs)[0] : nameInput).focus(), 0);
    };

    const waiting = async (s, name, id) => {
      clear(body);
      clear(foot);
      const msg = el('div', { class: 'acct-wait-msg' }, t(s.oauth ? 'acct.waitBrowser' : 'acct.waitLogin'));
      body.append(el('div', { class: 'acct-wait' }, el('div', { class: 'spinner' }), msg));
      foot.append(el('button', { class: 'btn', onclick: () => app.api('job_control', { id, action: 'cancel' }).catch(() => {}), text: t('dlg.cancel') }));
      const v = await watchJob(id, (v) => {
        if (v.message) { clear(msg); msg.append(linkify(v.message, app)); }
      });
      busyJob = null;
      if (v.state === 'done') {
        toast(t('acct.added', { name }), 'ok');
        close({ name });
        await app.reloadPlaces();
        app.showPage('files');
        (app.active || app.panes.left).navigate({ fs: 'remote', remote: name, path: '' });
        return;
      }
      clear(body);
      clear(foot);
      body.append(el('div', { class: 'banner' }, icon('error'), el('div', { text: v.state === 'cancelled' ? t('acct.cancelled') : (v.message || t('err.generic')) })));
      foot.append(
        el('button', { class: 'btn', onclick: () => close(null), text: t('dlg.close') }),
        el('button', { class: 'btn primary', onclick: () => form(s), text: t('acct.retry') }),
      );
    };

    pick();
    void busyJob;
    return root;
  }, { wide: true });
}

/** 側欄帳號的右鍵選單。 */
export function accountMenu(app, acc, x, y) {
  showMenu(x, y, [
    { icon: 'folder', label: t('acct.open'), run: () => { app.showPage('files'); (app.active || app.panes.left).navigate({ fs: 'remote', remote: acc.name, path: '' }); } },
    { icon: 'panes', label: t('menu.openOtherPane'), run: () => { app.showPage('files'); app.other(app.active || app.panes.left).navigate({ fs: 'remote', remote: acc.name, path: '' }); } },
    '-',
    { icon: 'x', label: t('acct.remove'), run: () => removeAccount(app, acc) },
  ]);
}

async function removeAccount(app, acc) {
  const ok = await confirmDialog({
    title: t('acct.removeTitle', { name: acc.name }),
    body: t('acct.removeBody'),
    ok: t('acct.remove'),
    danger: true,
  });
  if (!ok) return;
  try {
    await app.api('account_remove', { name: acc.name });
    toast(t('acct.removed', { name: acc.name }), 'ok');
    // 正在看這個帳號的窗格回到此電腦
    for (const p of Object.values(app.panes)) {
      if (p.loc.fs === 'remote' && p.loc.remote === acc.name) p.navigate({ fs: 'local', path: '' });
    }
    await app.reloadPlaces();
  } catch (e) { /* 已經提示 */ }
}
