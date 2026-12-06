// 設定頁。

import { el, icon, clear } from './util.js';
import { t } from './i18n.js';
import { toast } from './dialogs.js';

export class SettingsPage {
  constructor(app, root) {
    this.app = app;
    this.root = root;
  }

  async set(patch) {
    try {
      await this.app.api('settings_set', { patch });
      toast(t('settings.saved'), 'ok');
    } catch (e) { /* 已經提示 */ }
  }

  textInput(value, key, placeholder) {
    const input = el('input', { type: 'text', value, placeholder, spellcheck: 'false', dataset: { key } });
    input.addEventListener('change', () => this.set({ [key]: input.value.trim() }));
    return input;
  }

  render() {
    const s = this.app.settings;
    const r = this.root;
    clear(r);
    const select = (value, options, onchange) => {
      const sel = el('select', { onchange: () => onchange(sel.value) });
      for (const [v, label] of options) sel.append(el('option', { value: v, text: label, selected: v === value }));
      return sel;
    };
    const toggle = (checked, onchange) => {
      const input = el('input', { type: 'checkbox', checked, onchange: () => onchange(input.checked) });
      return el('label', { class: 'switch' }, input, el('i'));
    };
    const row = (label, control) => el('div', { class: 'set-row' }, el('span', { text: label }), control);
    const num = el('input', { type: 'number', min: '1', max: '8', value: String(s.max_jobs) });
    num.addEventListener('change', () => {
      const n = Math.max(1, Math.min(8, Number(num.value) || 2));
      num.value = String(n);
      this.set({ max_jobs: n });
    });
    const numInput = (value, { min, max, step = '1', key, int = true }) => {
      const input = el('input', { type: 'number', min: String(min), max: String(max), step, value: String(value), dataset: { key } });
      input.addEventListener('change', () => {
        let n = Number(input.value);
        if (!Number.isFinite(n)) n = Number(value);
        n = Math.max(min, Math.min(max, int ? Math.round(n) : n));
        input.value = String(n);
        this.set({ [key]: n });
      });
      return input;
    };
    r.append(
      el('div', { class: 'page-title' }, icon('gear', 'lg'), el('span', { text: t('settings.title') })),
      el('div', { class: 'settings' },
        el('div', { class: 'card' },
          row(t('settings.language'), select(s.language, [['zh-TW', '繁體中文'], ['en', 'English']], (v) => this.set({ language: v }))),
          row(t('settings.theme'), select(s.theme, [['system', t('settings.themeSystem')], ['light', t('settings.themeLight')], ['dark', t('settings.themeDark')]], (v) => this.set({ theme: v }))),
          row(t('settings.maxJobs'), num),
          row(t('settings.verify'), toggle(s.verify_copies, (v) => this.set({ verify_copies: v }))),
          row(t('settings.showHidden'), toggle(s.show_hidden, (v) => this.set({ show_hidden: v }))),
          row(t('settings.confirmRecycle'), toggle(s.confirm_recycle, (v) => this.set({ confirm_recycle: v }))),
          row(t('settings.dragMode'), select(s.drag_mode || 'explorer', [['explorer', t('settings.dragExplorer')], ['copy', t('settings.dragCopy')]], (v) => this.set({ drag_mode: v }))),
          el('p', { class: 'note', text: t('settings.dragHelp') }),
          row(t('settings.closeToTray'), toggle(s.close_to_tray, (v) => this.set({ close_to_tray: v })))),
        el('div', { class: 'card' },
          el('div', { class: 'sec-h', style: { marginTop: '12px' }, text: t('settings.cloud') }),
          row(t('settings.cloudTransfers'), numInput(s.cloud_transfers ?? 4, { min: 1, max: 16, key: 'cloud_transfers' })),
          row(t('settings.limitUp'), numInput(s.limit_up_mbps ?? 0, { min: 0, max: 100000, step: '0.1', key: 'limit_up_mbps', int: false })),
          row(t('settings.limitDown'), numInput(s.limit_down_mbps ?? 0, { min: 0, max: 100000, step: '0.1', key: 'limit_down_mbps', int: false }))),
        el('div', { class: 'card' },
          el('div', { class: 'sec-h', style: { marginTop: '12px' }, text: t('settings.downloads') }),
          row(t('settings.downloadDir'), this.textInput(s.download_dir || '', 'download_dir', t('settings.downloadDirHint'))),
          row(t('settings.dlConcurrent'), numInput(s.dl_concurrent ?? 3, { min: 1, max: 8, key: 'dl_concurrent' })),
          row(t('settings.dlCacheHours'), numInput(s.dl_cache_hours ?? 168, { min: 0, max: 8760, key: 'dl_cache_hours' })),
          el('p', { class: 'note', text: t('settings.dlCacheHelp') }),
          row(t('settings.dlMediaMode'), select(s.dl_media_mode || 'video', [['video', t('dl.media.video')], ['audio_m4a', t('dl.media.audio_m4a')], ['audio_mp3', t('dl.media.audio_mp3')]], (v) => this.set({ dl_media_mode: v }))),
          row(t('settings.dlMaxHeight'), select(String(s.dl_max_height ?? 1080), [2160, 1440, 1080, 720, 480, 360].map((h) => [String(h), `${h}p`]), (v) => this.set({ dl_max_height: Number(v) }))),
          el('p', { class: 'note', text: t('settings.dlLimitHelp') })),
        el('div', { class: 'card' },
          el('div', { class: 'sec-h', style: { marginTop: '12px' }, text: t('settings.automation') }),
          row(t('settings.notify'), select(s.notify || 'problems', [['problems', t('settings.notify.problems')], ['always', t('settings.notify.always')], ['never', t('settings.notify.never')]], (v) => this.set({ notify: v }))),
          row(t('settings.startWithWindows'), toggle(!!s.start_with_windows, (v) => this.set({ start_with_windows: v })))),
        el('div', { class: 'card' },
          el('div', { class: 'sec-h', style: { marginTop: '12px' }, text: t('settings.about') }),
          el('div', { class: 'about' },
            el('p', { text: `${t('appName')} · ${t('settings.version', { v: this.app.info.version })}` }),
            el('p', { text: t('settings.rules') })))),
    );
  }
}
