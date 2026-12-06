// 小工具：建元素、圖示、格式化、檔案類型。

import { t, isEnglish } from './i18n.js';

export function el(tag, attrs = {}, ...children) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k === 'class') e.className = v;
    else if (k === 'text') e.textContent = v;
    else if (k === 'style' && typeof v === 'object') Object.assign(e.style, v);
    else if (k.startsWith('on') && typeof v === 'function') e.addEventListener(k.slice(2), v);
    else if (k === 'dataset') Object.assign(e.dataset, v);
    else if (v === true) e.setAttribute(k, '');
    else e.setAttribute(k, v);
  }
  for (const c of children.flat()) {
    if (c === null || c === undefined || c === false) continue;
    e.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return e;
}

const SVGNS = 'http://www.w3.org/2000/svg';
export function icon(name, cls = '') {
  const s = document.createElementNS(SVGNS, 'svg');
  s.setAttribute('class', `ic ${cls}`.trim());
  s.setAttribute('aria-hidden', 'true');
  const u = document.createElementNS(SVGNS, 'use');
  u.setAttribute('href', `#i-${name}`);
  s.append(u);
  return s;
}

export function clear(node) {
  while (node.firstChild) node.firstChild.remove();
  return node;
}

export function fmtSize(n) {
  if (n === null || n === undefined) return '';
  if (n < 1024) return `${n} B`;
  const u = ['KB', 'MB', 'GB', 'TB', 'PB'];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return `${v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)} ${u[i]}`;
}

export function fmtSpeed(bps) {
  if (!bps || bps < 1) return '';
  return `${fmtSize(Math.round(bps))}/s`;
}

const pad = (n) => String(n).padStart(2, '0');
export function fmtTime(secs) {
  if (secs === null || secs === undefined) return '';
  const d = new Date(secs * 1000);
  return `${d.getFullYear()}/${pad(d.getMonth() + 1)}/${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function fmtAgo(secs) {
  return fmtTime(secs);
}

export function fmtDuration(s) {
  if (!isFinite(s) || s < 0) return '';
  s = Math.round(s);
  if (s < 60) return t('unit.s', { n: s });
  if (s < 3600) return `${t('unit.m', { n: Math.floor(s / 60) })} ${t('unit.s', { n: s % 60 })}`;
  return `${t('unit.h', { n: Math.floor(s / 3600) })} ${t('unit.m', { n: Math.floor((s % 3600) / 60) })}`;
}

const KINDS = {
  video: ['mp4', 'mkv', 'mov', 'avi', 'wmv', 'flv', 'webm', 'm4v', 'ts', 'mts', 'm2ts', 'mpg', 'mpeg', '3gp', 'rmvb', 'vob'],
  audio: ['mp3', 'flac', 'm4a', 'aac', 'wav', 'ogg', 'opus', 'wma', 'alac', 'aiff', 'ape'],
  image: ['jpg', 'jpeg', 'png', 'gif', 'webp', 'heic', 'heif', 'bmp', 'tif', 'tiff', 'svg', 'raw', 'cr2', 'cr3', 'nef', 'arw', 'dng', 'psd'],
  archive: ['zip', 'rar', '7z', 'tar', 'gz', 'tgz', 'bz2', 'xz', 'zst', 'iso', 'cab'],
  doc: ['pdf', 'doc', 'docx', 'xls', 'xlsx', 'ppt', 'pptx', 'txt', 'md', 'rtf', 'odt', 'ods', 'odp', 'csv', 'epub', 'srt', 'ass'],
};
const EXT2KIND = {};
for (const [k, list] of Object.entries(KINDS)) for (const e of list) EXT2KIND[e] = k;

export function extOf(name) {
  const i = name.lastIndexOf('.');
  return i > 0 ? name.slice(i + 1).toLowerCase() : '';
}

/** 項目的圖示、顏色類別、類型文字。 */
export function kindInfo(entry) {
  if (entry.target) return { icon: 'drive', cls: 'k-drive', type: t('type.drive') };
  if (entry.kind === 'dir') return { icon: 'folder', cls: 'k-dir', type: t('type.folder') };
  if (entry.kind === 'link') return { icon: 'link', cls: '', type: t('type.link') };
  const ext = extOf(entry.name);
  const k = EXT2KIND[ext];
  const E = ext.toUpperCase();
  if (!ext) return { icon: 'file', cls: '', type: t('type.fileNoExt') };
  if (k === 'video') return { icon: 'video', cls: 'k-video', type: t('type.video', { ext: E }) };
  if (k === 'audio') return { icon: 'audio', cls: 'k-audio', type: t('type.audio', { ext: E }) };
  if (k === 'image') return { icon: 'image', cls: 'k-image', type: t('type.image', { ext: E }) };
  if (k === 'archive') return { icon: 'archive', cls: 'k-archive', type: t('type.archive', { ext: E }) };
  if (k === 'doc') return { icon: 'doc', cls: 'k-doc', type: t('type.doc', { ext: E }) };
  return { icon: 'file', cls: '', type: t('type.file', { ext: E }) };
}

// 跟檔案總管一樣：數字照數值排，英文在中文前面（en 排序規則下中文字照 Unicode 順序排在拉丁字母後面）。
const collator = new Intl.Collator(['en', 'zh-Hant-TW'], { numeric: true, sensitivity: 'base' });
export function naturalCompare(a, b) {
  return collator.compare(a, b);
}

export function debounce(fn, ms) {
  let h = null;
  return (...args) => {
    clearTimeout(h);
    h = setTimeout(() => fn(...args), ms);
  };
}

/** 位置的顯示文字。 */
export function locText(loc) {
  if (!loc) return '';
  if (loc.fs === 'local') return loc.path === '' ? t('computer') : loc.path;
  return `${loc.remote}:${loc.path}`;
}

export function sameLoc(a, b) {
  return !!a && !!b && a.fs === b.fs && a.path === b.path && (a.remote || '') === (b.remote || '');
}

export function errText(e) {
  if (!e) return t('err.generic');
  if (typeof e === 'string') return e;
  return e.message || t('err.generic');
}

export { isEnglish };
