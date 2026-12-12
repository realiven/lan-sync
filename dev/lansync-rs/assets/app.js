/* LanSync 控制台前端：无框架、无构建步骤。
   状态全部来自 /api/state 初始快照 + SSE 增量事件。 */
(() => {
  'use strict';

  const $ = (sel, root = document) => root.querySelector(sel);
  const params = new URLSearchParams(location.search);
  let token = params.get('t') || localStorage.getItem('lansync.token') || '';
  if (params.get('t')) {
    localStorage.setItem('lansync.token', params.get('t'));
    // 地址栏保留带令牌的地址，方便按 README 收藏为书签后重新打开。
  }

  const ACTIVE = new Set(['queued', 'hashing', 'transferring', 'verifying']);
  const STATUS_TEXT = {
    queued: '排队', hashing: '哈希中', transferring: '传输中', verifying: '校验中',
    done: '完成', conflict: '冲突', skipped: '跳过', failed: '失败', blocked: '被占用'
  };
  const FOLDER_STATUS = {
    synced: ['已同步', 'badge-synced'], syncing: ['同步中', 'badge-syncing'],
    scanning: ['扫描中', 'badge-scanning'], offline: ['等待对端', 'badge-offline'],
    paused: ['已暂停', 'badge-paused'], error: ['错误', 'badge-error'], idle: ['待同步', 'badge-idle']
  };
  const DIR_TEXT = { up: '↑ 上传', down: '↓ 下载', delete: '✕ 删除' };
  const DIR_CLASS = { up: 'dir-up', down: 'dir-down', delete: 'dir-delete' };

  const state = {
    device: {}, server: {}, config: {}, folders: [], peers: [],
    stats: {}, items: new Map(), logs: [], connected: false, everConnected: false,
    filter: '', onlyActive: false, quickFilter: 'all', logFilter: '',
    sortKey: 'updated_at', sortDir: 'desc', lastConflictCount: 0, update: {}, updateJob: {},
    autoUpdateSupported: false
  };

  let renderTimer = null;
  let logsDirty = true;
  let sse = null;
  let notifiedUpdate = '';
  let updateModal = null;
  let updatingUntilRestart = false;
  let lastEventAt = Date.now();
  let lastDlAt = 0;
  let lastDlBytes = 0;
  let folderDragId = null;

  // ------------------------------------------------------------------ 工具
  const esc = (value) => String(value == null ? '' : value).replace(/[&<>"']/g, (c) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
  }[c]));

  function fmtBytes(n) {
    if (n == null || Number.isNaN(n)) return '—';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    let value = Math.max(0, Number(n));
    let i = 0;
    while (value >= 1024 && i < units.length - 1) { value /= 1024; i += 1; }
    return (i === 0 ? value.toFixed(0) : value.toFixed(1)) + ' ' + units[i];
  }

  function fmtTime(ts) {
    if (!ts) return '—';
    const d = new Date(Number(ts) * 1000);
    if (Number.isNaN(d.getTime())) return '—';
    return d.toLocaleString('zh-CN', { hour12: false, month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', second: '2-digit' });
  }

  function fmtClock(ts) {
    if (!ts) return '';
    const d = new Date(Number(ts) * 1000);
    return d.toLocaleTimeString('zh-CN', { hour12: false });
  }

  function fmtEta(seconds) {
    if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return '—';
    const s = Math.round(seconds);
    if (s < 60) return s + 's';
    if (s < 3600) return Math.floor(s / 60) + 'm' + String(s % 60).padStart(2, '0') + 's';
    return Math.floor(s / 3600) + 'h' + String(Math.floor((s % 3600) / 60)).padStart(2, '0') + 'm';
  }

  function slugify(text) {
    return String(text || '').toLowerCase().replace(/[^a-z0-9._-]+/g, '-').replace(/^[-._]+|[-._]+$/g, '').slice(0, 48);
  }

  function basename(path) {
    const parts = String(path || '').replace(/[\\/]+$/, '').split(/[\\/]/);
    return parts[parts.length - 1] || '';
  }

  function toast(message, kind = '') {
    const root = $('#toastRoot');
    const el = document.createElement('div');
    el.className = 'toast ' + kind;
    el.setAttribute('role', kind === 'err' ? 'alert' : 'status');
    el.textContent = message;
    root.appendChild(el);
    setTimeout(() => {
      el.style.opacity = '0';
      el.style.transition = 'opacity .25s';
      setTimeout(() => el.remove(), 260);
    }, kind === 'err' ? 6000 : 3500);
  }

  async function api(path, options = {}) {
    const headers = Object.assign({ 'Content-Type': 'application/json' }, options.headers || {});
    if (token) headers['X-LanSync-Token'] = token;
    const res = await fetch(path, Object.assign({}, options, { headers }));
    let data = {};
    try { data = await res.json(); } catch (_) { /* 非 JSON */ }
    if (res.status === 401) {
      showAuthGate();
      throw new Error('需要访问令牌');
    }
    if (!res.ok) throw new Error(data && data.error ? data.error : ('HTTP ' + res.status));
    return data;
  }

  // ------------------------------------------------------------------ 弹窗栈
  const modalStack = [];

  function openModal(html, opts = {}) {
    const overlay = document.createElement('div');
    overlay.className = 'modal-overlay';
    overlay.setAttribute('role', 'dialog');
    overlay.setAttribute('aria-modal', 'true');
    overlay.innerHTML = '<div class="modal' + (opts.wide ? ' modal-wide' : '') + '">' + html + '</div>';
    $('#modalRoot').appendChild(overlay);
    if (modalStack.length) modalStack[modalStack.length - 1].overlay.style.display = 'none';

    const handle = {
      overlay,
      el: overlay.firstElementChild,
      close() { closeModal(handle); }
    };
    overlay.addEventListener('mousedown', (e) => { if (e.target === overlay) handle.close(); });
    overlay.querySelectorAll('[data-close]').forEach((btn) => btn.addEventListener('click', () => handle.close()));
    modalStack.push(handle);
    return handle;
  }

  function closeModal(handle) {
    const idx = modalStack.indexOf(handle);
    if (idx < 0) return;
    modalStack.splice(idx, 1);
    handle.overlay.remove();
    const prev = modalStack[modalStack.length - 1];
    if (prev) prev.overlay.style.display = 'flex';
  }

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && modalStack.length) modalStack[modalStack.length - 1].close();
    const tag = (e.target && e.target.tagName || '').toLowerCase();
    const typing = tag === 'input' || tag === 'textarea' || tag === 'select' || (e.target && e.target.isContentEditable);
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
      e.preventDefault();
      $('#btnSync').click();
    } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      openCommandPalette();
    } else if (e.key === '/' && !typing && !modalStack.length) {
      e.preventDefault();
      $('#filterInput').focus();
    }
  });

  function modalHead(title) {
    return '<div class="modal-head"><h3>' + esc(title) + '</h3><button class="icon-btn" data-close title="关闭">✕</button></div>';
  }

  // ------------------------------------------------------------------ 鉴权兜底
  function showAuthGate() {
    if (document.querySelector('#authGateModal')) return;
    const m = openModal(
      modalHead('需要访问令牌') +
      '<div class="modal-body">' +
      '  <div class="field"><label>访问令牌</label><input id="authToken" placeholder="粘贴 UI 令牌" autocomplete="off" spellcheck="false" /></div>' +
      '  <div class="hint">令牌位于数据目录的 config.json，或服务日志中的启动地址（<code>?t=…</code>）。</div>' +
      '  <div class="err" id="authErr"></div>' +
      '</div>' +
      '<div class="modal-foot"><button class="btn btn-primary" id="authOk">保存并重连</button></div>'
    );
    m.overlay.id = 'authGateModal';
    const submit = () => {
      const value = $('#authToken', m.el).value.trim();
      if (!value) { $('#authErr', m.el).textContent = '请输入令牌'; return; }
      localStorage.setItem('lansync.token', value);
      location.reload();
    };
    $('#authOk', m.el).addEventListener('click', submit);
    $('#authToken', m.el).addEventListener('keydown', (e) => { if (e.key === 'Enter') submit(); });
    setTimeout(() => $('#authToken', m.el).focus(), 30);
  }

  // ------------------------------------------------------------------ 渲染
  function schedule() {
    // 不用 requestAnimationFrame：后台标签页/隐藏窗口会被浏览器暂停，
    // 数据明明已到却一直不渲染。setTimeout 合并渲染在前后台都可靠。
    if (renderTimer) return;
    renderTimer = setTimeout(() => { renderTimer = null; renderAll(); }, 30);
  }

  function renderAll() {
    renderHeader();
    renderFolders();
    renderPeers();
    renderItems();
    if (logsDirty) { renderLogs(); logsDirty = false; }
  }

  function renderHeader() {
    const d = state.device || {};
    $('#deviceName').textContent = d.device_name || 'LanSync';
    const modeText = d.mode === 'service' ? '后台服务' : '控制台';
    $('#deviceMeta').textContent = modeText + ' · v' + (d.version || '—') + ' · 同步端口 ' + (state.server.sync_port || '—');
    const pill = $('#connPill');
    pill.className = 'pill ' + (state.connected ? 'pill-ok' : (state.everConnected ? 'pill-err' : 'pill-wait'));
    pill.textContent = state.connected ? '实时连接' : (state.everConnected ? '连接中断' : '连接中');

    const upd = state.update || {};
    const updateBtn = $('#btnUpdate');
    if (upd.available && localStorage.getItem('lansync.skipVersion') !== upd.latest) {
      updateBtn.classList.remove('hidden');
      updateBtn.textContent = '新版本 v' + (upd.latest || '');
    } else {
      updateBtn.classList.add('hidden');
    }

    const s = state.stats || {};
    const active = (s.active || 0) > 0;
    const pct = active ? Math.max(0, Math.min(100, Number(s.percent) || 0)) : 0;
    const bar = $('#globalBar');
    bar.style.width = pct.toFixed(2) + '%';
    bar.parentElement.setAttribute('aria-valuenow', pct.toFixed(0));
    bar.className = 'bar-fill' + (active ? '' : ' is-idle');
    $('#globalPct').textContent = active ? pct.toFixed(1) + '%' : '空闲';
    const lastSync = (state.folders || []).reduce((m, f) => Math.max(m, Number(f.last_sync) || 0), 0);
    const labelEl = $('#globalLabel');
    const hasError = state.folders.some((f) => f.status === 'error');
    labelEl.textContent = active
      ? s.active + ' 项进行中'
      : (hasError ? '存在错误，点击定位' : (lastSync ? '空闲 · 上次同步 ' + fmtClock(lastSync) : '空闲'));
    labelEl.classList.toggle('error-clickable', hasError && !active);
    labelEl.title = hasError && !active ? '点击定位到出错的文件夹' : '';
    $('#globalBytes').textContent = active ? fmtBytes(s.done_bytes) + ' / ' + fmtBytes(s.total_bytes) : '—';
    $('#globalSpeed').textContent = active && s.speed > 0 ? fmtBytes(s.speed) + '/s' : '—';
    $('#globalEta').textContent = active ? '剩余 ' + fmtEta(s.eta) : '—';
  }

  function folderPercent(folderId) {
    let total = 0;
    let done = 0;
    state.items.forEach((item) => {
      if (item.folder_id !== folderId || !ACTIVE.has(item.status)) return;
      total += Number(item.size) || 0;
      done += Number(item.done) || 0;
    });
    if (total <= 0) return null;
    return Math.max(0, Math.min(100, (done * 100) / total));
  }

  function renderFolders() {
    const root = $('#folders');
    if (!state.folders.length) {
      root.innerHTML = '<div class="empty-hint" style="padding:10px 4px">还没有共享文件夹。点击「＋ 添加」选择一个目录，' +
        '各台设备添加同名文件夹即可自动配对。</div>';
      return;
    }
    root.innerHTML = state.folders.map((f) => {
      let badge = FOLDER_STATUS[f.status] || ['未知', 'badge-offline'];
      if (f.status === 'offline') {
        const onlinePeers = state.peers.filter((p) => p.online);
        if (!onlinePeers.length) {
          badge = ['未发现在线设备', 'badge-offline'];
        } else {
          const allowed = Array.isArray(f.peers) ? f.peers : [];
          const anyAllowed = allowed.length
            ? onlinePeers.some((p) => allowed.indexOf(p.device_id) >= 0)
            : true;
          badge = anyAllowed
            ? ['对方未共享这个文件夹', 'badge-offline']
            : ['没有授权设备在线', 'badge-offline'];
        }
      }
      const pct = folderPercent(f.id);
      const peers = (f.matched_peers || []).map((p) => p.name).join('、');
      const progress = pct == null ? '' :
        '<div class="folder-progress"><div class="bar"><div class="bar-fill" style="width:' + pct.toFixed(1) + '%"></div></div></div>';
      const conflictBadge = f.conflicts > 0
        ? '<button class="badge badge-conflict badge-clickable" data-act="conflicts" title="点击查看并处理冲突副本">冲突 ' + f.conflicts + '</button>' : '';
      return '' +
        '<div class="folder' + (f.enabled === false ? ' is-paused' : '') + '" data-id="' + esc(f.id) + '" draggable="true">' +
        '  <div class="folder-top">' +
        '    <div class="grow"><div class="folder-name" title="' + esc(f.name) + '">' + esc(f.name) + '</div></div>' +
        '    <span class="badge ' + badge[1] + '">' + badge[0] + '</span>' + conflictBadge +
        '  </div>' +
        '  <div class="folder-path" title="' + esc(f.path) + '">' + esc(f.path) + '</div>' +
        '  <div class="folder-meta">' +
        '    <span>' + (f.files || 0) + ' 个文件</span>' +
        '    <span>' + fmtBytes(f.bytes || 0) + '</span>' +
        '    <span>' + (peers ? '对端：' + esc(peers) : '无在线对端') + '</span>' +
        '    <span>' + (f.status === 'synced' && f.last_sync && Date.now() / 1000 - f.last_sync < 60
          ? '刚刚完成 · ' + (f.files || 0) + ' 个文件' : '最近 ' + fmtTime(f.last_sync)) + '</span>' +
        (f.pending ? '<span style="color:var(--accent)">待传 ' + f.pending + '</span>' : '') +
        '  </div>' +
        progress +
        (f.error ? '<div class="folder-meta" style="color:var(--red)">' + esc(f.error) + '</div>' : '') +
        '  <div class="folder-actions">' +
        '    <button class="btn btn-sm" data-act="sync">同步</button>' +
        '    <button class="btn btn-sm" data-act="open">打开</button>' +
        '    <button class="btn btn-sm" data-act="edit">设置</button>' +
        '  </div>' +
        '</div>';
    }).join('');
  }

  function renderTopology() {
    const root = $('#topology');
    if (!root) return;
    const peers = state.peers.filter((p) => p.online);
    if (!peers.length) { root.innerHTML = ''; return; }
    const aliases = (state.config && state.config.peer_aliases) || {};
    const w = 280, h = 96, cx = w / 2, cy = 18;
    const step = peers.length > 1 ? (w - 40) / (peers.length - 1) : 0;
    let svg = '<svg viewBox="0 0 ' + w + ' ' + h + '" width="100%" height="' + h + '" role="img" aria-label="设备连接示意">';
    svg += '<circle cx="' + cx + '" cy="' + cy + '" r="6" fill="var(--accent)"/>';
    svg += '<text x="' + cx + '" y="' + (cy + 19) + '" text-anchor="middle" font-size="9" fill="var(--text-faint)">本机</text>';
    peers.forEach((p, i) => {
      const x = peers.length > 1 ? 20 + step * i : cx;
      const y = 72;
      const name = (p.device_id && aliases[p.device_id]) || p.name;
      svg += '<line x1="' + cx + '" y1="' + (cy + 6) + '" x2="' + x + '" y2="' + (y - 6) + '" stroke="var(--border)" stroke-width="1"/>';
      svg += '<circle cx="' + x + '" cy="' + y + '" r="5" fill="var(--green)"/>';
      svg += '<text x="' + x + '" y="' + (y + 16) + '" text-anchor="middle" font-size="8" fill="var(--text-dim)">' + esc(String(name || '').slice(0, 12)) + '</text>';
    });
    svg += '</svg>';
    root.innerHTML = svg;
  }

  function renderPeers() {
    const root = $('#peers');
    const online = state.peers.filter((p) => p.online).length;
    $('#peerCount').textContent = state.peers.length ? (online + ' / ' + state.peers.length + ' 在线') : '';
    if (!state.peers.length) {
      root.innerHTML = '<div class="empty-hint" style="padding:6px 4px">未发现设备。确保所有电脑在同一网段、使用相同配对码。' +
        '组播被禁用时可手动添加 IP:端口。</div>';
      return;
    }
    root.innerHTML = state.peers.map((p) => {
      const manual = !p.device_id;
      const mine = state.folders.filter((f) => f.enabled !== false).map((f) => f.id);
      const theirs = p.folders || [];
      const shared = mine.filter((id) => theirs.indexOf(id) >= 0);
      const label = manual ? '手动'
        : (shared.length ? ('可同步：' + shared.join('、'))
          : (theirs.length ? ('声明了 ' + theirs.length + ' 个，但没有和本机相同的标识') : '未声明共享'));
      const offlineText = (!p.online && p.last_seen) ? ' · 最后在线 ' + fmtTime(p.last_seen) : '';
      const aliases = (state.config && state.config.peer_aliases) || {};
      const alias = p.device_id ? aliases[p.device_id] : '';
      const shownName = alias || p.name;
      const actions = manual
        ? '<button class="link danger" data-remove="' + esc(p.address + ':' + p.port) + '">移除</button>'
        : '<button class="link" data-rename="' + esc(p.device_id) + '" title="给这台设备起个容易认的名字">备注</button>';
      return '' +
        '<div class="peer">' +
        '  <span class="dot' + (p.online ? ' online' : '') + '"></span>' +
        '  <div class="peer-main">' +
        '    <div class="peer-name" title="' + esc(p.name) + '">' + esc(shownName) + '</div>' +
        '    <div class="peer-meta">' + esc(p.address || '—') + ':' + (p.port || '') + ' · ' + label + esc(offlineText) +
          (p.last_error ? ' · <span class="peer-err" title="' + esc(p.last_error) + '">' +
            esc(p.last_error.length > 24 ? p.last_error.slice(0, 24) + '…' : p.last_error) + '</span>' : '') +
          '</div>' +
        '  </div>' + actions +
        '</div>';
    }).join('');
    renderTopology();
  }

  function sortedItems() {
    const filter = state.filter.trim().toLowerCase();
    let rows = Array.from(state.items.values());
    if (state.onlyActive) rows = rows.filter((i) => ACTIVE.has(i.status));
    if (state.quickFilter === 'conflict') rows = rows.filter((i) => i.status === 'conflict');
    else if (state.quickFilter === 'failed') rows = rows.filter((i) => i.status === 'failed' || i.status === 'blocked');
    else if (state.quickFilter === 'active') rows = rows.filter((i) => ACTIVE.has(i.status));
    if (filter) {
      rows = rows.filter((i) =>
        String(i.relpath).toLowerCase().includes(filter) ||
        String(i.folder_name).toLowerCase().includes(filter) ||
        String(i.peer_name).toLowerCase().includes(filter));
    }
    const rank = (i) => ACTIVE.has(i.status) ? 0 : (i.status === 'conflict' ? 1 : 2);
    const key = state.sortKey;
    const dir = state.sortDir === 'asc' ? 1 : -1;
    rows.sort((a, b) => {
      const ra = rank(a), rb = rank(b);
      if (key === 'updated_at' && ra !== rb) return ra - rb;
      if (key === 'size' || key === 'percent' || key === 'speed') {
        return ((Number(a[key]) || 0) - (Number(b[key]) || 0)) * dir;
      }
      return String(a[key] || '').localeCompare(String(b[key] || ''), 'zh-CN') * dir;
    });
    return rows;
  }

  const itemRowCache = new Map();

  function buildItemRow(item) {
    const size = Number(item.size) || 0;
    const done = Number(item.done) || 0;
    const pct = size > 0 ? Math.min(100, (done / size) * 100) : (item.status === 'done' || item.status === 'conflict' ? 100 : 0);
    const fillClass = item.status === 'done' ? ' is-done' : (item.status === 'conflict' ? ' is-warn' : '');
    const statusClass = 'st st-' + esc(item.status);
    const text = STATUS_TEXT[item.status] || item.status;
    const speed = item.status === 'transferring' && item.speed > 0 ? fmtBytes(item.speed) + '/s' : '';
    const title = item.error ? ' title="' + esc(item.error) + '"' : '';
    const errBtn = item.error
      ? '<button class="link err-link" data-error="' + esc(item.error) + '" title="查看完整错误">详情</button>' : '';
    const dir = item.direction || 'up';
    const label = (DIR_TEXT[dir] || dir) + ' ' + item.relpath + ' ' + pct.toFixed(0) + '% ' + text;
    return '' +
      '<tr data-key="' + esc(item.key) + '" aria-label="' + esc(label) + '">' +
      '  <td data-label="方向"><span class="dir ' + (DIR_CLASS[dir] || '') + '">' + (DIR_TEXT[dir] || dir) + '</span></td>' +
      '  <td class="cell-folder" data-label="文件夹" title="' + esc(item.folder_name) + '">' + esc(item.folder_name) + '</td>' +
      '  <td class="cell-path" data-label="路径"><span class="path-text" title="' + esc(item.relpath) + '">' + esc(item.relpath) + '</span></td>' +
      '  <td class="num mono" data-label="大小">' + (size ? fmtBytes(size) : '—') + '</td>' +
      '  <td data-label="进度"><div class="progress-cell"><div class="bar" role="progressbar" aria-label="' + esc(item.relpath) + ' 进度" aria-valuemin="0" aria-valuemax="100" aria-valuenow="' + pct.toFixed(0) + '"><div class="bar-fill' + fillClass + '" style="width:' + pct.toFixed(1) + '%"></div></div>' +
      '      <span class="pct mono">' + (size ? pct.toFixed(0) : (item.status === 'done' ? '100' : '0')) + '%</span></div></td>' +
      '  <td class="num mono cell-speed" data-label="速度">' + (speed || '—') + '</td>' +
      '  <td data-label="状态"><span class="' + statusClass + '"' + title + '>' + esc(text) + '</span>' + errBtn + '</td>' +
      '</tr>';
  }

  function renderItems() {
    const body = $('#itemsBody');
    const empty = $('#emptyState');
    const rows = sortedItems();
    const shown = rows.slice(0, 400);
    const activeCount = rows.filter((i) => ACTIVE.has(i.status)).length;
    $('#itemSummary').textContent = rows.length
      ? (rows.length + ' 条' + (activeCount ? ' · ' + activeCount + ' 进行中' : '') +
         (rows.length > 400 ? ' · 仅显示前 400 条' : ''))
      : '';

    if (!shown.length) {
      body.innerHTML = '';
      itemRowCache.clear();
      empty.classList.remove('hidden');
      const noFolders = !state.folders.length;
      empty.querySelector('.empty-title').textContent = noFolders
        ? '还没有开始同步'
        : (state.items.size ? '没有符合条件的条目' : '暂无传输任务');
      return;
    }
    empty.classList.add('hidden');

    // 差量更新：按 key 复用 DOM 行，避免整表 innerHTML 造成的 hover/焦点/选中丢失。
    const wanted = new Set(shown.map((i) => String(i.key)));
    for (const [key, entry] of itemRowCache) {
      if (!wanted.has(key)) { entry.el.remove(); itemRowCache.delete(key); }
    }
    shown.forEach((item) => {
      const key = String(item.key);
      const html = buildItemRow(item);
      let entry = itemRowCache.get(key);
      if (!entry || entry.html !== html) {
        const tpl = document.createElement('tbody');
        tpl.innerHTML = html;
        const el = tpl.firstElementChild;
        if (entry) entry.el.replaceWith(el);
        entry = { html, el };
        itemRowCache.set(key, entry);
      }
      body.appendChild(entry.el);
    });
  }

  function renderLogs() {
    const root = $('#logs');
    const nearBottom = root.scrollHeight - root.scrollTop - root.clientHeight < 40;
    const q = state.logFilter.trim().toLowerCase();
    const filtered = q
      ? state.logs.filter((l) => String(l.message || '').toLowerCase().includes(q) ||
          String(l.level || '').toLowerCase().includes(q))
      : state.logs;
    const rows = filtered.slice(-250);
    root.innerHTML = rows.map((log) => {
      const level = String(log.level || 'INFO').toUpperCase();
      return '<div class="log-row">' +
        '<span class="log-time">' + esc(fmtClock(log.time)) + '</span>' +
        '<span class="log-level log-' + esc(level) + '">' + esc(level) + '</span>' +
        '<span class="log-msg">' + esc(log.message) + '</span>' +
        '</div>';
    }).join('');
    if (nearBottom) root.scrollTop = root.scrollHeight;
  }

  function pushLog(event) {
    state.logs.push({
      level: event.level || 'INFO',
      time: event.time || Date.now() / 1000,
      logger: event.logger || 'lansync',
      message: event.message || ''
    });
    if (state.logs.length > 400) state.logs.splice(0, state.logs.length - 400);
    logsDirty = true;
  }

  // ------------------------------------------------------------------ 数据同步
  async function loadState() {
    const data = await api('/api/state');
    const s = data.state;
    state.device = s.device || {};
    state.server = s.server || {};
    state.config = s.config || {};
    state.folders = s.folders || [];
    state.peers = s.peers || [];
    state.stats = s.stats || {};
    state.items = new Map((s.items || []).map((i) => [i.key, i]));
    state.logs = s.logs || [];
    state.update = s.update || {};
    state.updateJob = s.update_job || {};
    state.autoUpdateSupported = !!s.auto_update_supported;
    state.lastConflictCount = (state.folders || []).reduce((n, f) => n + (Number(f.conflicts) || 0), 0);
    logsDirty = true;
    schedule();
  }

  function connectEvents() {
    if (sse) sse.close();
    const q = token ? ('?t=' + encodeURIComponent(token)) : '';
    sse = new EventSource('/api/events' + q);
    sse.addEventListener('hello', () => { state.connected = true; state.everConnected = true; lastEventAt = Date.now(); schedule(); });
    sse.addEventListener('stats', (e) => {
      lastEventAt = Date.now();
      try { state.stats = JSON.parse(e.data).stats || {}; } catch (_) { return; }
      schedule();
    });
    sse.addEventListener('items', (e) => {
      try {
        const payload = JSON.parse(e.data);
        (payload.items || []).forEach((i) => state.items.set(i.key, i));
      } catch (_) { return; }
      schedule();
    });
    sse.addEventListener('items_remove', (e) => {
      try {
        const payload = JSON.parse(e.data);
        (payload.keys || []).forEach((k) => state.items.delete(k));
      } catch (_) { return; }
      schedule();
    });
    sse.addEventListener('folders', (e) => {
      try { state.folders = JSON.parse(e.data).folders || []; } catch (_) { return; }
      const total = state.folders.reduce((n, f) => n + (Number(f.conflicts) || 0), 0);
      if (total > state.lastConflictCount) {
        toast('新增 ' + (total - state.lastConflictCount) + ' 个冲突，点文件夹上的「冲突」查看', 'err');
      }
      state.lastConflictCount = total;
      schedule();
    });
    sse.addEventListener('peers', (e) => {
      try { state.peers = JSON.parse(e.data).peers || []; } catch (_) { return; }
      schedule();
    });
    sse.addEventListener('log', (e) => {
      try { pushLog(JSON.parse(e.data)); } catch (_) { return; }
      schedule();
    });
    sse.addEventListener('update', (e) => {
      try { state.update = JSON.parse(e.data).update || {}; } catch (_) { return; }
      const u = state.update;
      if (u.available && u.latest && notifiedUpdate !== u.latest &&
          localStorage.getItem('lansync.skipVersion') !== u.latest) {
        notifiedUpdate = u.latest;
        toast('发现新版本 v' + u.latest + '，点击右上角查看', 'ok');
      }
      syncUpdateModal();
      schedule();
    });
    sse.addEventListener('update_job', (e) => {
      try { state.updateJob = JSON.parse(e.data).job || {}; } catch (_) { return; }
      if (state.updateJob.running) updatingUntilRestart = true;
      syncUpdateModal();
      schedule();
    });
    sse.addEventListener('hello', () => {
      state.connected = true;
      if (updatingUntilRestart) {
        updatingUntilRestart = false;
        if (updateModal) { updateModal.close(); updateModal = null; }
        loadState().then(() => {
          toast('LanSync 已更新并重启（v' + (state.device.version || '?') + '）', 'ok');
        }).catch(() => {});
      }
      schedule();
    });
    sse.addEventListener('folder_synced', () => { /* folders 事件会跟进 */ });
    sse.onopen = () => { state.connected = true; schedule(); };
    sse.onerror = () => { state.connected = false; schedule(); };
  }

  // ------------------------------------------------------------------ 命令面板
  function openCommandPalette() {
    const commands = [
      { label: '立即同步', hint: 'Ctrl+S', run: () => $('#btnSync').click() },
      { label: '添加共享文件夹', run: () => openAddFolder() },
      { label: '设置 / 配对口令', run: () => openSettings() },
      { label: '检测更新', run: () => $('#btnCheckUpdate').click() },
      { label: '清空日志', run: () => { state.logs = []; renderLogs(); toast('日志已清空', 'ok'); } }
    ];
    state.folders.forEach((f) => commands.push({
      label: '同步文件夹：' + f.name,
      hint: f.id,
      run: () => api('/api/folders/' + encodeURIComponent(f.id) + '/sync', { method: 'POST', body: '{}' })
        .then(() => toast('已开始同步 ' + f.name, 'ok')).catch((e) => toast(e.message, 'err'))
    }));
    state.peers.forEach((p) => commands.push({
      label: '设备：' + p.name, hint: p.address + ':' + p.port, run: () => {}
    }));

    let hits = [];
    let selected = 0;
    const m = openModal(
      modalHead('快速操作') +
      '<div class="modal-body"><input id="cmdInput" class="filter" style="width:100%" placeholder="输入命令或名称…" autocomplete="off" />' +
      '<div id="cmdList" class="cmd-list"></div></div>' +
      '<div class="modal-foot"><span class="hint">↑↓ 选择 · Enter 执行 · Esc 关闭</span></div>'
    );
    const render = () => {
      const q = $('#cmdInput', m.el).value.trim().toLowerCase();
      hits = commands.filter((c) => !q || c.label.toLowerCase().includes(q) ||
        (c.hint || '').toLowerCase().includes(q)).slice(0, 12);
      if (selected >= hits.length) selected = 0;
      $('#cmdList', m.el).innerHTML = hits.length
        ? hits.map((c, i) => '<button class="cmd-item' + (i === selected ? ' selected' : '') + '" data-i="' + i + '">' +
            '<span>' + esc(c.label) + '</span>' + (c.hint ? '<span class="muted small">' + esc(c.hint) + '</span>' : '') + '</button>').join('')
        : '<div class="empty-hint">没有匹配项</div>';
    };
    const runAt = (i) => {
      const cmd = hits[i];
      if (!cmd) return;
      m.close();
      cmd.run();
    };
    $('#cmdInput', m.el).addEventListener('input', () => { selected = 0; render(); });
    $('#cmdInput', m.el).addEventListener('keydown', (e) => {
      if (e.key === 'ArrowDown') { selected = Math.min(selected + 1, hits.length - 1); render(); e.preventDefault(); }
      else if (e.key === 'ArrowUp') { selected = Math.max(selected - 1, 0); render(); e.preventDefault(); }
      else if (e.key === 'Enter') { runAt(selected); e.preventDefault(); }
    });
    $('#cmdList', m.el).addEventListener('click', (e) => {
      const btn = e.target.closest('.cmd-item');
      if (btn) runAt(Number(btn.dataset.i));
    });
    render();
    setTimeout(() => $('#cmdInput', m.el).focus(), 30);
  }

  // ------------------------------------------------------------------ 交互
  function bindHandlers() {
    $('#itemsBody').addEventListener('click', (e) => {
      const btn = e.target.closest('.err-link');
      if (!btn) return;
      toast(btn.getAttribute('data-error') || '无错误详情', 'err');
    });

    document.querySelectorAll('.chip[data-quick]').forEach((chip) => {
      chip.addEventListener('click', () => {
        state.quickFilter = chip.dataset.quick;
        document.querySelectorAll('.chip[data-quick]').forEach((c) => c.classList.toggle('active', c === chip));
        itemRowCache.clear();
        schedule();
      });
    });
    document.querySelectorAll('th[data-sort]').forEach((th) => {
      th.addEventListener('click', () => {
        const key = th.dataset.sort;
        if (state.sortKey === key) state.sortDir = state.sortDir === 'asc' ? 'desc' : 'asc';
        else { state.sortKey = key; state.sortDir = 'asc'; }
        itemRowCache.clear();
        schedule();
      });
    });
    $('#logFilter').addEventListener('input', (e) => { state.logFilter = e.target.value; renderLogs(); });
    $('#btnExportLog').addEventListener('click', () => {
      const text = state.logs.map((l) => [fmtClock(l.time), l.level, l.message].join('  ')).join('\n');
      const blob = new Blob([text], { type: 'text/plain;charset=utf-8' });
      const a = document.createElement('a');
      a.href = URL.createObjectURL(blob);
      a.download = 'lansync-log.txt';
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 1000);
    });

    $('#globalLabel').addEventListener('click', () => {
      const badge = document.querySelector('.folder .badge-error');
      if (!badge) { toast('没有找到出错的文件夹', 'err'); return; }
      const card = badge.closest('.folder');
      if (!card) return;
      card.scrollIntoView({ behavior: 'smooth', block: 'center' });
      card.style.outline = '2px solid var(--amber)';
      setTimeout(() => { card.style.outline = ''; }, 2500);
    });

    $('#btnSync').addEventListener('click', async () => {
      if (!state.folders.length) {
        toast('请先添加一个共享文件夹，再点立即同步', 'err');
        return;
      }
      const online = state.peers.filter((p) => p.online).length;
      if (!online) toast('还没有在线设备：本机仍会扫描，等其他电脑配对后自动开始同步', 'err');
      const btn = $('#btnSync');
      const oldText = btn.textContent;
      btn.disabled = true;
      btn.textContent = '请求中…';
      try { await api('/api/sync', { method: 'POST', body: '{}' }); toast('已请求立即同步', 'ok'); }
      catch (e) { toast(e.message, 'err'); }
      finally { btn.disabled = false; btn.textContent = oldText; }
    });

    $('#btnSettings').addEventListener('click', () => openSettings());
    $('#btnAddFolder').addEventListener('click', () => openAddFolder());
    $('#btnUpdate').addEventListener('click', () => openUpdateModal());

    $('#btnCheckUpdate').addEventListener('click', async () => {
      const btn = $('#btnCheckUpdate');
      const oldText = btn.textContent;
      btn.disabled = true;
      btn.textContent = '检测中…';
      try {
        const data = await api('/api/update/check', { method: 'POST', body: '{}' });
        const u = data.update || {};
        state.update = u;
        renderHeader();
        if (u.configured === false) {
          toast('还没填更新地址，请在 设置 → 高级设置 里填 owner/repo', 'err');
        } else if (u.error) {
          toast('检测失败：' + u.error, 'err');
        } else if (u.available) {
          toast('发现新版本 v' + (u.latest || ''), 'ok');
          openUpdateModal();
        } else {
          toast('已是最新版本 v' + (u.current || state.device.version || ''), 'ok');
        }
      } catch (e) {
        toast('检测失败：' + e.message, 'err');
      } finally {
        btn.disabled = false;
        btn.textContent = oldText;
      }
    });

    $('#folders').addEventListener('dragstart', (e) => {
      const card = e.target.closest('.folder');
      if (!card) return;
      folderDragId = card.dataset.id;
      if (e.dataTransfer) e.dataTransfer.effectAllowed = 'move';
    });
    $('#folders').addEventListener('dragover', (e) => {
      if (folderDragId) e.preventDefault();
    });
    $('#folders').addEventListener('drop', async (e) => {
      if (!folderDragId) return;
      e.preventDefault();
      const dragId = folderDragId;
      folderDragId = null;
      const card = e.target.closest('.folder');
      if (!card) return;
      const targetId = card.dataset.id;
      if (!targetId || targetId === dragId) return;
      const ids = state.folders.map((f) => f.id);
      const from = ids.indexOf(dragId), to = ids.indexOf(targetId);
      if (from < 0 || to < 0) return;
      ids.splice(from, 1);
      ids.splice(to, 0, dragId);
      const byId = {};
      state.folders.forEach((f) => { byId[f.id] = f; });
      state.folders = ids.map((id) => byId[id]);
      schedule();
      try {
        await api('/api/folders/order', { method: 'POST', body: JSON.stringify({ ids }) });
        toast('文件夹顺序已保存', 'ok');
      } catch (err) { toast(err.message, 'err'); }
    });

    $('#folders').addEventListener('click', async (e) => {
      const btn = e.target.closest('button[data-act]');
      if (!btn) return;
      const card = btn.closest('.folder');
      const id = card && card.dataset.id;
      const folder = state.folders.find((f) => f.id === id);
      if (!folder) return;
      const act = btn.dataset.act;
      if (act === 'conflicts') {
        openConflicts(folder);
        return;
      }
      if (act === 'sync') {
        try { await api('/api/folders/' + encodeURIComponent(id) + '/sync', { method: 'POST', body: '{}' }); toast('已开始同步 ' + folder.name, 'ok'); }
        catch (err) { toast(err.message, 'err'); }
      } else if (act === 'open') {
        try {
          const r = await api('/api/reveal', { method: 'POST', body: JSON.stringify({ folder_id: id }) });
          if (!r.ok) toast('无法打开目录（服务模式下请在资源管理器手动打开）', 'err');
        } catch (err) { toast(err.message, 'err'); }
      } else if (act === 'edit') {
        openFolderEdit(folder);
      }
    });

    $('#peers').addEventListener('click', async (e) => {
      const renameBtn = e.target.closest('button[data-rename]');
      if (renameBtn) {
        const deviceId = renameBtn.dataset.rename;
        const aliases = Object.assign({}, (state.config && state.config.peer_aliases) || {});
        const current = aliases[deviceId] || '';
        const value = window.prompt('给这台设备起个名字（留空则恢复默认）：', current);
        if (value === null) return;
        if (value.trim()) aliases[deviceId] = value.trim();
        else delete aliases[deviceId];
        try {
          const data = await api('/api/settings', { method: 'POST', body: JSON.stringify({ peer_aliases: aliases }) });
          state.config = data.config || state.config;
          toast('设备备注已保存', 'ok');
          await refreshLite();
        } catch (err) { toast(err.message, 'err'); }
        return;
      }
      const btn = e.target.closest('button[data-remove]');
      if (!btn) return;
      const entry = btn.dataset.remove;
      try {
        await api('/api/peers?entry=' + encodeURIComponent(entry), { method: 'DELETE' });
        toast('已移除手动对端', 'ok');
        await refreshLite();
      } catch (err) { toast(err.message, 'err'); }
    });

    $('#peerForm').addEventListener('submit', async (e) => {
      e.preventDefault();
      const input = $('#peerInput');
      const value = input.value.trim();
      if (!value) return;
      // 支持粘贴纯 IP、http(s)://IP:端口、或整行日志；缺端口时默认 8788。
      const stripped = value.replace(/^https?:\/\//i, '').replace(/\/.*$/, '');
      const m = stripped.match(/(\d{1,3}(?:\.\d{1,3}){3})(?::(\d{2,5}))?/);
      const address = m ? (m[2] ? m[1] + ':' + m[2] : m[1] + ':8788') : stripped;
      try {
        await api('/api/peers', { method: 'POST', body: JSON.stringify({ address }) });
        input.value = '';
        toast('已添加手动对端 ' + address + '，正在握手', 'ok');
        await refreshLite();
      } catch (err) { toast(err.message, 'err'); }
    });

    $('#filterInput').addEventListener('input', (e) => {
      state.filter = e.target.value;
      schedule();
    });
    $('#onlyActive').addEventListener('change', (e) => {
      state.onlyActive = e.target.checked;
      schedule();
    });
    $('#btnLogFull').addEventListener('click', (e) => {
      const bar = document.querySelector('.logbar');
      const on = bar.classList.toggle('log-full');
      e.currentTarget.textContent = on ? '还原' : '全屏';
      renderLogs();
    });
    $('#btnClearLog').addEventListener('click', () => {
      state.logs = [];
      logsDirty = true;
      schedule();
    });
  }

  async function refreshLite() {
    try {
      const data = await api('/api/state');
      const s = data.state;
      state.peers = s.peers || [];
      state.folders = s.folders || [];
      state.config = s.config || {};
      state.server = s.server || {};
      schedule();
    } catch (_) { /* 忽略 */ }
  }

  // ------------------------------------------------------------------ 添加文件夹
  function openAddFolder() {
    const m = openModal(
      modalHead('添加共享文件夹') +
      '<div class="modal-body">' +
      '  <div class="field"><label>要同步的文件夹</label>' +
      '    <div class="field-inline"><input id="afPath" placeholder="点「浏览…」选一个文件夹" autocomplete="off" spellcheck="false" />' +
      '    <button class="btn btn-sm" id="afBrowse">浏览…</button></div>' +
      '    <div class="hint">其他电脑也添加一个<b>同名</b>的文件夹，各台就会自动配对同步。</div>' +
      '  </div>' +
      '  <div class="field"><label>显示名称（可留空，默认用文件夹名）</label><input id="afName" placeholder="项目资料" autocomplete="off" /></div>' +
      '  <div class="err" id="afErr"></div>' +
      '</div>' +
      '<div class="modal-foot"><button class="btn" data-close>取消</button>' +
      '<button class="btn btn-primary" id="afOk">添加并开始同步</button></div>'
    );
    const pathInput = $('#afPath', m.el);
    const nameInput = $('#afName', m.el);
    let nameTouched = false;
    nameInput.addEventListener('input', () => { nameTouched = true; });
    pathInput.addEventListener('input', () => {
      if (!nameTouched) nameInput.value = basename(pathInput.value);
    });

    $('#afBrowse', m.el).addEventListener('click', () => {
      openBrowser(pathInput.value, (picked) => {
        pathInput.value = picked;
        if (!nameTouched) nameInput.value = basename(picked);
      });
    });

    $('#afOk', m.el).addEventListener('click', async () => {
      const path = pathInput.value.trim();
      const err = $('#afErr', m.el);
      const okBtn = $('#afOk', m.el);
      err.textContent = '';
      if (!path) { err.textContent = '请先选择要同步的文件夹'; return; }
      const body = {
        path,
        name: nameInput.value.trim() || undefined
      };
      okBtn.disabled = true;
      okBtn.textContent = '添加中…';
      try {
        await api('/api/folders', { method: 'POST', body: JSON.stringify(body) });
        m.close();
        const shownName = nameInput.value.trim() || basename(path);
        toast('已添加「' + shownName + '」，正在扫描文件', 'ok');
        await refreshLite();
      } catch (e) {
        err.textContent = e.message;
        okBtn.disabled = false;
        okBtn.textContent = '添加并开始同步';
      }
    });
    setTimeout(() => pathInput.focus(), 30);
  }

  // ------------------------------------------------------------------ 目录浏览器
  async function openBrowser(startPath, onPick) {
    const m = openModal(
      modalHead('选择文件夹') +
      '<div class="modal-body">' +
      '  <div class="browser-path" id="brPath">…</div>' +
      '  <div class="browser-list" id="brList"><div class="browser-empty">正在读取…</div></div>' +
      '  <div class="err" id="brErr"></div>' +
      '</div>' +
      '<div class="modal-foot">' +
      '  <button class="btn" id="brUp">上级</button>' +
      '  <button class="btn" data-close>取消</button>' +
      '  <button class="btn btn-primary" id="brPick">选择此文件夹</button>' +
      '</div>', { wide: true }
    );
    let current = startPath || '';
    let parent = null;

    const load = async (path) => {
      const err = $('#brErr', m.el);
      err.textContent = '';
      try {
        const data = await api('/api/browse?path=' + encodeURIComponent(path || ''));
        const listing = data.listing;
        current = listing.path || '';
        parent = listing.parent;
        $('#brPath', m.el).textContent = current || '此电脑';
        if (listing.error) err.textContent = listing.error;
        const list = $('#brList', m.el);
        const items = [];
        if (listing.drives && listing.drives.length) {
          listing.drives.forEach((drive) => {
            items.push('<div class="browser-item" data-path="' + esc(drive) + '"><span class="ico">▣</span>' + esc(drive) + '</div>');
          });
        }
        if (listing.dirs) {
          listing.dirs.forEach((dir) => {
            items.push('<div class="browser-item" data-path="' + esc(dir.path) + '"><span class="ico">▸</span>' + esc(dir.name) + '</div>');
          });
        }
        list.innerHTML = items.length ? items.join('') : '<div class="browser-empty">没有子文件夹</div>';
        list.querySelectorAll('.browser-item').forEach((row) => {
          row.addEventListener('click', () => load(row.dataset.path));
        });
      } catch (e) {
        err.textContent = e.message;
      }
    };

    $('#brUp', m.el).addEventListener('click', () => { if (parent) load(parent); });
    $('#brPick', m.el).addEventListener('click', () => {
      if (!current) { $('#brErr', m.el).textContent = '请先进入一个文件夹'; return; }
      onPick(current);
      m.close();
    });
    await load(current);
  }

  // ------------------------------------------------------------------ 编辑文件夹
  function openFolderEdit(folder) {
    const peers = state.peers.filter((p) => p.device_id);
    const selected = new Set(folder.peers || []);
    const peerRows = peers.length
      ? peers.map((p) =>
        '<label class="peer-check"><input type="checkbox" value="' + esc(p.device_id) + '"' +
        (selected.has(p.device_id) ? ' checked' : '') + ' /> ' + esc(p.name) +
        ' <span class="muted small">(' + esc((p.address || '') + ':' + (p.port || '')) + ')</span></label>').join('')
      : '<div class="hint">尚无已识别设备。不勾选表示与所有受信设备同步。</div>';

    const m = openModal(
      modalHead('文件夹设置 · ' + folder.name) +
      '<div class="modal-body">' +
      '  <div class="field"><label>显示名称</label><input id="feName" value="' + esc(folder.name) + '" /></div>' +
      '  <div class="field"><label>路径（不可修改）</label><div class="browser-path">' + esc(folder.path) + '</div></div>' +
      '  <label class="check"><input type="checkbox" id="feEnabled"' + (folder.enabled ? ' checked' : '') + ' /> 启用此文件夹</label>' +
      '  <div class="field"><label>参与同步的设备</label><div class="peer-checks">' + peerRows + '</div>' +
      '    <div class="hint">不勾选任何设备 = 与所有通过集群口令验证的设备同步。</div></div>' +
      '  <div class="err" id="feErr"></div>' +
      '</div>' +
      '<div class="modal-foot">' +
      '  <button class="btn btn-danger left" id="feDelete">移除文件夹</button>' +
      '  <button class="btn" data-close>取消</button>' +
      '  <button class="btn btn-primary" id="feSave">保存</button>' +
      '</div>'
    );

    $('#feSave', m.el).addEventListener('click', async () => {
      const err = $('#feErr', m.el);
      err.textContent = '';
      const chosen = Array.from(m.el.querySelectorAll('.peer-checks input:checked')).map((i) => i.value);
      try {
        await api('/api/folders/' + encodeURIComponent(folder.id), {
          method: 'PATCH',
          body: JSON.stringify({
            name: $('#feName', m.el).value.trim(),
            enabled: $('#feEnabled', m.el).checked,
            peers: chosen
          })
        });
        m.close();
        toast('已保存设置', 'ok');
        await refreshLite();
      } catch (e) { err.textContent = e.message; }
    });

    $('#feDelete', m.el).addEventListener('click', async () => {
      if (!window.confirm('确定移除「' + folder.name + '」？\n\n只停止同步并清除本机索引，不会删除磁盘文件。')) return;
      try {
        await api('/api/folders/' + encodeURIComponent(folder.id), { method: 'DELETE' });
        m.close();
        toast('已移除文件夹', 'ok');
        await refreshLite();
      } catch (e) { $('#feErr', m.el).textContent = e.message; }
    });
  }

  // ------------------------------------------------------------------ 更新提示
  function openUpdateModal() {
    const u = state.update || {};
    const job = state.updateJob || {};
    if (!u.available && !job.running && !job.error) {
      toast('当前已是最新版本', 'ok');
      return;
    }
    if (updateModal) { syncUpdateModal(); return; }

    const raw = u.asset_url || u.url || '';
    const safe = /^https:\/\//i.test(raw) ? raw : '';
    const published = u.published_at ? String(u.published_at).slice(0, 10) : '';
    const handle = openModal(
      modalHead('发现新版本 v' + (u.latest || '')) +
      '<div class="modal-body">' +
      '  <div class="update-meta">' +
      '    <span>当前 v' + esc(u.current || state.device.version || '') + '</span>' +
      (published ? '<span>发布于 ' + esc(published) + '</span>' : '') +
      (u.asset_name ? '<span>安装包：' + esc(u.asset_name) + '</span>' : '') +
      '  </div>' +
      '  <div id="updNotes" class="update-notes' + (u.notes ? '' : ' hidden') + '">' + esc(u.notes || '') + '</div>' +
      '  <div id="updProgress" class="hidden">' +
      '    <div class="bar bar-lg"><div id="updBar" class="bar-fill" style="width:0%"></div></div>' +
      '    <div class="update-meta" style="margin-top:8px">' +
      '      <span id="updPhase">准备中…</span><span id="updBytes"></span><span id="updPct"></span>' +
      '    </div>' +
      '    <div id="updDetails" class="update-details"></div>' +
      '    <div class="err" id="updError"></div>' +
      '  </div>' +
      '  <div class="hint" id="updHint"></div>' +
      '</div>' +
      '<div class="modal-foot">' +
      '  <button class="btn" data-close>稍后</button>' +
      '  <button class="btn" id="updSkip">跳过此版本</button>' +
      '  <a id="updManual" class="btn' + (safe ? '' : ' hidden') + '" href="' + esc(safe) + '" target="_blank" rel="noopener">手动下载</a>' +
      '  <button class="btn btn-primary" id="btnApplyUpdate">立即更新</button>' +
      '</div>'
    );
    const originalClose = handle.close.bind(handle);
    handle.close = () => {
      if (updatingUntilRestart && !window.confirm('更新正在安装，关闭弹窗不会取消更新。确定关闭吗？')) return;
      if (updateModal === handle) updateModal = null;
      originalClose();
    };
    updateModal = handle;

    const skipBtn = $('#updSkip', handle.el);
    if (skipBtn) skipBtn.addEventListener('click', () => {
      localStorage.setItem('lansync.skipVersion', u.latest || '');
      toast('已跳过 v' + (u.latest || '') + '，下次发现不再提醒', 'ok');
      handle.close();
    });

    $('#btnApplyUpdate', handle.el).addEventListener('click', async (event) => {
      const btn = event.currentTarget;
      btn.disabled = true;
      btn.textContent = '正在准备…';
      try {
        const data = await api('/api/update/apply', { method: 'POST', body: '{}' });
        state.updateJob = data.job || {};
        updatingUntilRestart = true;
        syncUpdateModal();
      } catch (e) {
        btn.disabled = false;
        btn.textContent = '立即更新';
        $('#updProgress', handle.el).classList.remove('hidden');
        $('#updError', handle.el).textContent = e.message;
      }
    });
    syncUpdateModal();
  }

  function syncUpdateModal() {
    if (!updateModal) return;
    const root = updateModal.el;
    const job = state.updateJob || {};
    const running = !!job.running;
    const failed = !running && !!job.error;
    const done = !running && job.ok === true;
    const busy = running || failed || done;

    const notes = $('#updNotes', root);
    if (notes) {
      notes.classList.toggle('hidden', busy);
      const u = state.update || {};
      if (u.notes) {
        notes.innerHTML = esc(u.notes)
          .replace(/^#{1,3}\s*(.*)$/gm, '<b>$1</b>')
          .replace(/^\s*[-*]\s+(.*)$/gm, '• $1');
      }
    }
    const prog = $('#updProgress', root);
    if (prog) prog.classList.toggle('hidden', !busy);

    const pct = Math.max(0, Math.min(100, Number(job.percent) || 0));
    const bar = $('#updBar', root);
    if (bar) bar.style.width = pct.toFixed(1) + '%';
    const phase = $('#updPhase', root);
    if (phase) phase.textContent = job.phase || (running ? '准备中…' : '');
    const bytes = $('#updBytes', root);
    if (bytes) {
      let extra = '';
      if (running && job.total) {
        const now = Date.now();
        const dl = Number(job.downloaded) || 0;
        if (lastDlAt && dl >= lastDlBytes && now > lastDlAt) {
          const speed = (dl - lastDlBytes) / ((now - lastDlAt) / 1000);
          if (speed > 1) {
            extra = ' · ' + fmtBytes(speed) + '/s';
            const remain = (Number(job.total) - dl) / speed;
            if (remain > 0) extra += ' · 剩余 ' + fmtEta(remain);
          }
        }
        lastDlAt = now;
        lastDlBytes = dl;
      } else if (!running) {
        lastDlAt = 0;
        lastDlBytes = 0;
      }
      const main = job.total
        ? fmtBytes(job.downloaded) + ' / ' + fmtBytes(job.total)
        : (job.downloaded ? fmtBytes(job.downloaded) : '');
      bytes.textContent = main + extra;
    }
    const pctEl = $('#updPct', root);
    if (pctEl) pctEl.textContent = busy ? pct.toFixed(0) + '%' : '';
    const errEl = $('#updError', root);
    if (errEl) errEl.textContent = job.error || '';

    // 阶段明细：逐条追加，✓/✗/▸ 用颜色区分，自动滚到底。
    const detailsEl = $('#updDetails', root);
    if (detailsEl) {
      const lines = Array.isArray(job.details) ? job.details : [];
      const rendered = detailsEl.children.length;
      for (let i = rendered; i < lines.length; i++) {
        const row = document.createElement('div');
        const text = String(lines[i]);
        row.className = 'update-detail' +
          (text.indexOf('✓') === 0 ? ' ok' : (text.indexOf('✗') === 0 ? ' err' : (text.indexOf('▸') === 0 ? ' step' : '')));
        row.textContent = text;
        detailsEl.appendChild(row);
      }
      if (rendered !== lines.length) detailsEl.scrollTop = detailsEl.scrollHeight;
    }

    const applyBtn = $('#btnApplyUpdate', root);
    if (applyBtn) {
      const done = job.ok === true;
      const hide = running || done || !state.autoUpdateSupported || !(state.update || {}).available;
      applyBtn.classList.toggle('hidden', hide);
      if (!running && !done) { applyBtn.disabled = false; applyBtn.textContent = failed ? '重试更新' : '立即更新'; }
    }
    const manual = $('#updManual', root);
    if (manual) manual.classList.toggle('hidden', running || !manual.getAttribute('href'));
    const hint = $('#updHint', root);
    if (hint) {
      if (running) hint.textContent = '正在更新，请勿关闭程序；完成后会自动重启并重新连接。';
      else if (job.ok === true) hint.textContent = '✓ 程序已替换完成，正在等待新版本启动并重新连接…';
      else if (failed) hint.textContent = '更新失败，程序仍在正常运行。原因：' + (job.error || '未知') + '。可点「重试更新」或手动下载。';
      else if (!state.autoUpdateSupported) hint.textContent = '当前用源码方式运行，程序不能替换自己。请点「手动下载」获取 exe，或改用 exe 方式运行后自动更新。';
      else hint.textContent = '将从 GitHub 官方 Release 下载并校验；更新完成后程序会自动重启。';
    }
  }

  // ------------------------------------------------------------------ 冲突
  async function openConflicts(folder) {
    let rows = [];
    try {
      const data = await api('/api/conflicts?folder_id=' + encodeURIComponent(folder.id));
      rows = data.conflicts || [];
    } catch (e) {
      toast('读取冲突列表失败：' + e.message, 'err');
      return;
    }
    const dirOf = (p) => {
      const parts = String(p || '').replace(/[\\/]+$/, '').split(/[\\/]/);
      parts.pop();
      return parts.join('/') || '.';
    };
    const body = rows.length
      ? rows.map((c) => {
          return '<div class="conflict-row" data-id="' + esc(c.id) + '">' +
            '<div class="conflict-path" title="' + esc(c.relpath) + '">' + esc(c.relpath) + '</div>' +
            '<div class="conflict-meta">副本：' + esc(c.conflict_path) + ' · ' + fmtTime(c.created_at) +
            (c.peer_device ? ' · 来自 ' + esc(c.peer_device) : '') + '</div>' +
            '<div class="conflict-actions">' +
            '<button class="btn btn-sm" data-open="conflict">打开副本</button>' +
            '<button class="btn btn-sm" data-open="origin">打开原文件</button>' +
            '<button class="btn btn-sm" data-open="dir">所在目录</button>' +
            '<button class="btn btn-sm btn-danger" data-resolve>标记已处理</button>' +
            '</div></div>';
        }).join('')
      : '<div class="empty-hint">这个文件夹目前没有待处理的冲突。</div>';
    const m = openModal(
      modalHead('冲突副本 · ' + folder.name) +
      '<div class="modal-body"><div class="pair-hint">两台电脑都改过同一文件时，LanSync 不会覆盖任何一方：原路径保留较新版本，另一方保存为名字带「冲突副本」的文件。确认内容已合并后，可删除副本或点「标记已处理」。同一文件最多自动保留 10 个副本。</div>' + body + '</div>' +
      '<div class="modal-foot"><button class="btn" id="confClearAll">全部标记已处理</button><button class="btn" data-close>关闭</button></div>',
      { wide: true }
    );
    const clearAll = $('#confClearAll', m.el);
    if (clearAll) clearAll.addEventListener('click', async () => {
      const ids = rows.map((r) => Number(r.id));
      if (!ids.length) return;
      try {
        await api('/api/conflicts/resolve', { method: 'POST', body: JSON.stringify({ ids }) });
        state.folders = state.folders.map((f) => f.id === folder.id
          ? Object.assign({}, f, { conflicts: 0 }) : f);
        m.close();
        schedule();
        toast('已把 ' + ids.length + ' 个冲突标记为处理完成', 'ok');
      } catch (err) { toast(err.message, 'err'); }
    });

    m.el.addEventListener('click', async (e) => {
      const rowEl = e.target.closest('.conflict-row');
      if (!rowEl) return;
      const btn = e.target.closest('button');
      if (!btn) return;
      const id = Number(rowEl.dataset.id);
      const row = rows.find((r) => Number(r.id) === id);
      if (!row) return;
      if (btn.hasAttribute('data-resolve')) {
        try {
          await api('/api/conflicts/resolve', { method: 'POST', body: JSON.stringify({ id }) });
          rowEl.remove();
          state.folders = state.folders.map((f) => f.id === folder.id
            ? Object.assign({}, f, { conflicts: Math.max(0, (f.conflicts || 1) - 1) }) : f);
          schedule();
          toast('已标记为处理完成，磁盘副本未删除', 'ok');
        } catch (err) { toast(err.message, 'err'); }
        return;
      }
      const which = btn.getAttribute('data-open');
      const relpath = which === 'conflict' ? row.conflict_path
        : (which === 'origin' ? row.relpath : dirOf(row.relpath));
      try {
        const r = await api('/api/reveal', {
          method: 'POST', body: JSON.stringify({ folder_id: folder.id, relpath })
        });
        if (!r.ok) toast('打不开，服务模式下请手动到目录里找', 'err');
      } catch (err) { toast(err.message, 'err'); }
    });
  }

  // ------------------------------------------------------------------ 设置
  async function copyText(text, okMsg) {
    try {
      await navigator.clipboard.writeText(text);
      toast(okMsg, 'ok');
    } catch (_) {
      const ta = document.createElement('textarea');
      ta.value = text;
      document.body.appendChild(ta);
      ta.select();
      try { document.execCommand('copy'); toast(okMsg, 'ok'); }
      catch (e) { toast('复制失败，请手动选择', 'err'); }
      ta.remove();
    }
  }

  function openSettings() {
    const cfg = state.config || {};
    const patterns = (cfg.ignore_patterns || []).join('\n');
    const m = openModal(
      modalHead('设置') +
      '<div class="modal-body">' +
      '  <div class="pair-card">' +
      '    <div class="pair-title">配对多台电脑（每台都做一次即可）</div>' +
      '    <div class="pair-hint">所有电脑用<b>同一个配对码</b>就会互相连上、一起同步，几台都行。做法：随便挑一台电脑复制配对码，再到其他每台电脑粘贴一次。</div>' +
      '    <div class="pair-steps">' +
      '      <div class="pair-step"><span class="pair-num">1</span>' +
      '        <div class="pair-body"><div>在<b>任意一台</b>复制配对码</div>' +
      '          <button class="btn btn-primary btn-sm" id="setCopy">复制配对码</button></div></div>' +
      '      <div class="pair-step"><span class="pair-num">2</span>' +
      '        <div class="pair-body"><div>到<b>其他每台</b>粘贴，点「完成配对」</div>' +
      '          <div class="field-inline"><input id="setNewSecret" type="text" placeholder="粘贴配对码" autocomplete="off" spellcheck="false" />' +
      '          <button class="btn btn-sm" id="setPair">完成配对</button></div></div></div>' +
      '    </div>' +
      '    <div class="hint">配对码：<b id="setSecret" class="mono">' + esc(cfg.cluster_secret || '') + '</b>（不用手抄，点上面的按钮复制即可）<br />' +
      '      配对完成后，连上的电脑会出现在左侧「局域网设备」里，实时显示在线状态和各台同步进度。</div>' +
      '    <div class="err" id="pairErr"></div>' +
      '  </div>' +
      '  <div class="desk-card">' +
      '    <div class="pair-title">桌面图标</div>' +
      '    <div class="pair-hint">在这台运行 LanSync 的电脑上放一个桌面图标，以后双击就能打开，不用再找程序文件。</div>' +
      '    <div class="desk-head"><button class="btn btn-sm" id="setShortcut">放到桌面</button>' +
      '      <span class="hint" id="setShortcutMsg"></span></div>' +
      '  </div>' +
      '  <details class="adv"><summary>高级设置（一般不用改）</summary>' +
      '    <div class="adv-body">' +
      '      <div class="field-row">' +
      '        <div class="field"><label>扫描间隔（秒）</label><input id="setScan" type="number" min="1" max="60" value="' + esc(cfg.scan_interval || 3) + '" /></div>' +
      '        <div class="field"><label>同时传输文件数</label><input id="setConc" type="number" min="1" max="8" value="' + esc(cfg.max_concurrency || 3) + '" /></div>' +
      '      </div>' +
      '      <div class="field-row">' +
      '        <div class="field"><label>单文件大小上限（MB，0=不限）</label><input id="setMax" type="number" min="0" value="' + esc(cfg.max_file_size_mb || 0) + '" /></div>' +
      '        <div class="field"><label>删除记录保留（天）</label><input id="setTomb" type="number" min="1" max="365" value="' + esc(cfg.tombstone_days || 30) + '" /></div>' +
      '      </div>' +
      '      <div class="field-row">' +
      '        <div class="field"><label>回收区保留（天）</label><input id="setTrash" type="number" min="1" max="365" value="' + esc(cfg.trash_days || 30) + '" /></div>' +
      '        <div class="field"><label>每个文件最多保留冲突副本</label><input id="setConf" type="number" min="0" max="1000" value="' + esc(cfg.max_conflicts == null ? 10 : cfg.max_conflicts) + '" /></div>' +
      '      </div>' +
      '      <label class="check"><input type="checkbox" id="setDiscovery"' + (cfg.discovery_enabled ? ' checked' : '') + ' /> 自动发现局域网内的其他电脑</label>' +
      '      <div class="field"><label>自动更新</label>' +
      '        <label class="check"><input type="checkbox" id="setUpdate"' + (cfg.update_enabled !== false ? ' checked' : '') + ' /> 自动检查新版本（每 ' + esc(cfg.update_interval_hours || 6) + ' 小时）</label>' +
      '        <div class="field-inline"><input id="setRepo" value="' + esc(cfg.update_repo || '') + '" placeholder="owner/repo" spellcheck="false" />' +
      '          <button class="btn btn-sm" id="setCheckNow">立即检查</button></div>' +
      '        <div class="hint" id="setCheckResult">当前 v' + esc(state.device.version || '') + '</div>' +
      '      </div>' +
      '      <div class="field"><label>忽略规则（每行一个，不用懂，默认即可）</label>' +
      '        <div class="hint">按顺序匹配，第一条生效；`!` 开头表示例外，必须写在宽泛规则之前。也可在共享文件夹根放一个 `.lansyncignore`（格式相同，优先于这里）。</div>' +
      '        <textarea id="setIgnore" spellcheck="false">' + esc(patterns) + '</textarea></div>' +
      '      <div class="field"><label>诊断信息</label><div class="hint">' +
      '        数据目录：<code>' + esc(cfg.data_dir || '') + '</code><br />' +
      '        同步端口：' + esc(state.server.sync_port || cfg.sync_port || '') + ' · 设备 ID：<code>' + esc((state.device.device_id || '').slice(0, 12)) + '…</code>' +
      '      </div></div>' +
      '      <div class="err" id="setErr"></div>' +
      '      <div style="margin-top:10px"><button class="btn btn-primary btn-sm" id="setSave">保存高级设置</button></div>' +
      '    </div>' +
      '  </details>' +
      '</div>' +
      '<div class="modal-foot"><button class="btn btn-danger left" id="setQuit">退出 LanSync</button>' +
      '<button class="btn" data-close>关闭</button></div>', { wide: true }
    );

    $('#setCopy', m.el).addEventListener('click', async () => {
      await copyText(cfg.cluster_secret || '', '配对码已复制，去其他电脑粘贴，然后点「完成配对」');
      m.close();
    });

    $('#setPair', m.el).addEventListener('click', async () => {
      const err = $('#pairErr', m.el);
      err.textContent = '';
      const secret = $('#setNewSecret', m.el).value.trim();
      if (!secret) { err.textContent = '请先粘贴其他电脑的配对码'; return; }
      if (secret === (cfg.cluster_secret || '')) { err.textContent = '这就是本机的配对码，请粘贴其他电脑的'; return; }
      const okBtn = $('#setPair', m.el);
      okBtn.disabled = true;
      okBtn.textContent = '配对中…';
      try {
        const data = await api('/api/settings', { method: 'POST', body: JSON.stringify({ cluster_secret: secret }) });
        state.config = data.config || state.config;
        m.close();
        toast('配对成功！稍等几秒，其他电脑会出现在左侧「局域网设备」', 'ok');
        await refreshLite();
      } catch (e) {
        err.textContent = e.message;
        okBtn.disabled = false;
        okBtn.textContent = '完成配对';
      }
    });

    $('#setShortcut', m.el).addEventListener('click', async () => {
      const btn = $('#setShortcut', m.el);
      const msg = $('#setShortcutMsg', m.el);
      btn.disabled = true;
      btn.textContent = '正在创建…';
      msg.textContent = '';
      try {
        await api('/api/shortcut', { method: 'POST', body: '{}' });
        btn.textContent = '重新放一个';
        msg.textContent = '已放到桌面，双击就能打开';
        toast('已在桌面创建 LanSync 图标', 'ok');
      } catch (e) {
        btn.textContent = '放到桌面';
        msg.textContent = e.message;
      } finally {
        btn.disabled = false;
      }
    });

    $('#setCheckNow', m.el).addEventListener('click', async () => {
      const out = $('#setCheckResult', m.el);
      out.textContent = '正在检查…';
      try {
        const data = await api('/api/update/check', { method: 'POST', body: '{}' });
        const u = data.update || {};
        state.update = u;
        renderHeader();
        if (u.error) out.textContent = '检查失败：' + u.error;
        else if (u.available) out.textContent = '发现新版本 v' + u.latest + '（当前 v' + u.current + '）';
        else out.textContent = '已是最新版本（v' + (u.current || state.device.version) + '）';
      } catch (e) {
        out.textContent = '检查失败：' + e.message;
      }
    });

    $('#setQuit', m.el).addEventListener('click', async () => {
      if (!window.confirm('退出 LanSync？\n\n如果它作为 Windows 服务运行，会在服务管理器里显示为已停止。')) return;
      try {
        await api('/api/quit', { method: 'POST', body: '{}' });
        m.close();
        toast('LanSync 正在退出', 'ok');
      } catch (e) { toast(e.message, 'err'); }
    });

    $('#setSave', m.el).addEventListener('click', async () => {
      const err = $('#setErr', m.el);
      err.textContent = '';
      const body = {
        scan_interval: Number($('#setScan', m.el).value),
        max_concurrency: Number($('#setConc', m.el).value),
        max_file_size_mb: Number($('#setMax', m.el).value),
        tombstone_days: Number($('#setTomb', m.el).value),
        trash_days: Number($('#setTrash', m.el).value),
        max_conflicts: Number($('#setConf', m.el).value),
        discovery_enabled: $('#setDiscovery', m.el).checked,
        update_enabled: $('#setUpdate', m.el).checked,
        update_repo: $('#setRepo', m.el).value.trim(),
        ignore_patterns: $('#setIgnore', m.el).value.split('\n').map((s) => s.trim()).filter(Boolean)
      };
      try {
        const data = await api('/api/settings', { method: 'POST', body: JSON.stringify(body) });
        state.config = data.config || state.config;
        m.close();
        toast('高级设置已保存', 'ok');
        await refreshLite();
      } catch (e) { err.textContent = e.message; }
    });
  }

  // ------------------------------------------------------------------ 启动
  async function init() {
    bindHandlers();
    try {
      await loadState();
    } catch (e) {
      if (e.message !== '需要访问令牌') toast('无法连接服务：' + e.message, 'err');
    }
    connectEvents();
    // SSE 看门狗：服务端每 15s 发 hello 保活；超过 45s 无事件则重连并全量重拉，
    // 防止队列溢出丢事件后进度永久错位。everConnected 保证断线后仍能重连。
    setInterval(() => {
      if (Date.now() - lastEventAt > 45000 && state.everConnected) {
        state.connected = false;
        schedule();
        connectEvents();
        loadState().catch(() => {});
        lastEventAt = Date.now();
      }
    }, 10000);
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();