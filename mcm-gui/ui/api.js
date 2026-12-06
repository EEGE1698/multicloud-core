// 跟後端講話：視窗版走 Tauri 的 invoke／事件；瀏覽器（測試）走 HTTP 橋（長輪詢拿事件）。
// 兩條路最後都進同一個 App::call，所以行為一樣。

const tauri = window.__TAURI__;
const token = new URLSearchParams(location.search).get('token') || '';
const listeners = new Map();
let polling = false;

export const isTauri = !!(tauri && tauri.core);

export async function call(cmd, args = {}) {
  if (isTauri) {
    return await tauri.core.invoke('api', { cmd, args });
  }
  const r = await fetch('/api/call', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-MCM-Token': token },
    body: JSON.stringify({ cmd, args }),
  });
  const j = await r.json();
  if (j.error) throw j.error;
  return j.ok;
}

function dispatch(name, payload) {
  for (const cb of listeners.get(name) || []) {
    try { cb(payload); } catch (e) { console.error(e); }
  }
}

async function pollLoop() {
  let after = 0;
  try {
    const b = await call('events_since', { after: 0, timeout_ms: 0 });
    after = b.latest;
  } catch (e) { /* 下一輪再試 */ }
  for (;;) {
    try {
      const r = await fetch(`/api/events?after=${after}`, { headers: { 'X-MCM-Token': token } });
      const b = await r.json();
      if (b.gap) dispatch('resync', {});
      for (const ev of b.events || []) dispatch(ev.name, ev.payload);
      after = b.latest ?? after;
    } catch (e) {
      await new Promise((res) => setTimeout(res, 1000));
    }
  }
}

export function on(name, cb) {
  if (!listeners.has(name)) {
    listeners.set(name, []);
    if (isTauri && name !== 'resync') tauri.event.listen(name, (e) => dispatch(name, e.payload));
  }
  listeners.get(name).push(cb);
  if (!isTauri && !polling) {
    polling = true;
    pollLoop();
  }
}

export function off(name, cb) {
  const list = listeners.get(name);
  if (!list) return;
  const i = list.indexOf(cb);
  if (i >= 0) list.splice(i, 1);
}
