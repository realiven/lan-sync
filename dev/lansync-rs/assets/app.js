/* LanSync Web 前端 —— 现代界面，通过本机 HTTP API 与后端通信。
   认证：URL 带 ?t=token，后端下发 HttpOnly Cookie，之后 fetch 自动带 Cookie。 */
(function () {
  'use strict';

  // ---------- 全局状态 ----------
  var state = null;
  var tasks = []; // 通用耗时任务进度（扫描/清空/导出/导入/检查更新），由 SSE task 事件实时更新
  var dismissedTasks = {}; // 用户手动点掉的卡片 id：后续进度/定时重绘不再让它出现
  var page = 'home';
  var events = null;
  var themeTouched = false; // 本会话用户是否手动切过主题（避免 SSE 刷新覆盖）
  // 更新页的临时 UI 状态：SSE 刷新会重建页面，需保留用户操作结果（否则点检查更新后结果被冲掉）。
  var updateUi = { checking: false, resultHtml: '', applyHidden: true, checkTask: null };
  var modalCtx = {};
  var authWarned = false; // 401 只提示一次，避免 SSE 刷新刷屏
  var trashSeq = 0; // 异步页面请求序号，避免 SSE 刷新竞态
  var settingsShown = false; // 设置页渲染后 SSE 刷新不再重建，避免清空正在编辑的输入
  var histState = { dir: 'all', folder: '', q: '', records: [], lastLoad: 0, seq: 0, total: 0, limit: 500, shown: 100 }; // 同步记录筛选与缓存

  // ---------- 工具 ----------
  function $(sel) { return document.querySelector(sel); }
  function $$(sel, root) { return Array.prototype.slice.call((root || document).querySelectorAll(sel)); }
  function esc(s) {
    return String(s == null ? '' : s).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }
  function fmtSize(n) {
    n = Number(n) || 0;
    if (n < 1024) return n + ' B';
    if (n < 1048576) return (n / 1024).toFixed(1) + ' KB';
    if (n < 1073741824) return (n / 1048576).toFixed(1) + ' MB';
    return (n / 1073741824).toFixed(2) + ' GB';
  }
  function fmtSpeed(n) { return n && n > 0 ? fmtSize(n) + '/s' : ''; }
  function fmtTime(ts) {
    if (!ts) return '—';
    try { return new Date(ts * 1000).toLocaleString('zh-CN', { hour12: false }); }
    catch (_) { return '—'; }
  }
  function fmtDur(sec) {
    sec = Number(sec) || 0;
    if (sec < 60) return Math.round(sec) + ' 秒';
    if (sec < 3600) return Math.floor(sec / 60) + ' 分钟';
    return (sec / 3600).toFixed(1) + ' 小时';
  }

  // ---------- API ----------
  async function api(path, body, method) {
    var opt = { cache: 'no-store' };
    if (method) opt.method = method;
    if (body !== undefined) {
      opt.method = method || 'POST';
      opt.headers = { 'Content-Type': 'application/json' };
      opt.body = JSON.stringify(body);
    }
    var r = await fetch(path, opt);
    if (r.status === 401) {
      if (!authWarned) {
        authWarned = true;
        showToast('会话已失效，请重新打开 LanSync 窗口', 'err');
      }
      throw new Error('unauthorized');
    }
    var j = await r.json().catch(function () { return { ok: false, error: 'HTTP ' + r.status }; });
    // 后端失败时可能只返回 {ok:false, resolved:0} 而没有 error 字段：不能当成功。
    if (!r.ok || j.ok === false) throw new Error(j.error || ('HTTP ' + r.status));
    return j;
  }
  function run(fn) {
    return function () {
      var p = fn.apply(this, arguments);
      if (p && p.catch) p.catch(function (e) { showToast('操作失败：' + e.message, 'err'); });
    };
  }

  // ---------- toast ----------
  function showToast(msg, kind) {
    var wrap = $('#toast');
    var el = document.createElement('div');
    el.className = 'toast ' + (kind || '');
    el.textContent = msg;
    wrap.appendChild(el);
    setTimeout(function () { el.classList.add('fade'); setTimeout(function () { el.remove(); }, 320); }, 3400);
  }

  // ---------- 通用任务进度浮层 ----------
  // 扫描/清空回收区/导出/导入/检查更新这类一次性耗时操作，用右下角浮层实时显示
  // 阶段+百分比+逐条明细；SSE 的 task 事件直接更新它，不触发整页刷新打断操作。
  function dismissTask(id) {
    dismissedTasks[id] = true;
    var keys = Object.keys(dismissedTasks);
    if (keys.length > 20) delete dismissedTasks[keys[0]];
    tasks = tasks.filter(function (t) { return t.id !== id; });
    var card = $('#taskOverlay .task-card[data-tid="' + id + '"]');
    if (card) card.remove();
  }
  function upsertTask(task) {
    if (!task || !task.id || dismissedTasks[task.id]) return;
    // 检查更新的进度直接显示在「检查更新」页内，不再弹右下角浮层（浮层关不掉、会挡住界面）。
    if (task.name === '检查更新') {
      updateUi.checkTask = task;
      if (page === 'update') renderUpdate();
      return;
    }
    var idx = -1;
    for (var i = 0; i < tasks.length; i++) { if (tasks[i].id === task.id) { idx = i; break; } }
    if (idx >= 0) tasks[idx] = task; else tasks.push(task);
    if (tasks.length > 6) tasks.splice(0, tasks.length - 6);
    renderTaskOverlay();
  }
  // 快照任务对账纯函数（无 DOM 依赖，便于独立测试）：
  // 1) 补本地没有的任务；2) 本地仍 running 而快照已是终态时用快照收尾（兜底 overflow/断连丢的 task 事件）；
  // 3) 运行中的任务绝不拿快照覆盖进度（防回跳）；4) 检查更新页内嵌卡片同样做终态对账。返回检查更新卡是否变更。
  function mergeTaskSnapshots(tasks, stateTasks, dismissedTasks, updateUi) {
    var checkChanged = false;
    (stateTasks || []).forEach(function (st) {
      if (!st || !st.id) return;
      if (st.name === '检查更新') {
        var cur = updateUi.checkTask;
        if (cur && cur.id === st.id) {
          if (cur.state === 'running' && st.state !== 'running') {
            updateUi.checkTask = st;
            checkChanged = true;
          }
        } else if (st.state === 'running' && !cur) {
          updateUi.checkTask = st;
          checkChanged = true;
        }
        return;
      }
      if (dismissedTasks && dismissedTasks[st.id]) return;
      var idx = -1;
      for (var i = 0; i < tasks.length; i++) { if (tasks[i].id === st.id) { idx = i; break; } }
      if (idx < 0) {
        tasks.push(st);
      } else if (tasks[idx].state === 'running' && st.state !== 'running') {
        tasks[idx] = st;
      }
    });
    return checkChanged;
  }

  // 增量更新：卡片按 id 复用，收到进度事件只改文字与进度条宽度；
  // 整块 innerHTML 重建会让每张卡片重播滑入动画，表现为「一直闪」。
  // 下载/安装更新的进度不进这里：它内嵌在「检查更新」页里（jobHtml），由
  // update_job SSE 事件触发页面刷新，不再弹右下角浮层重复提示。
  function renderTaskOverlay() {
    var box = $('#taskOverlay');
    if (!box) return;
    var now = Date.now() / 1000;
    var visible = tasks.filter(function (t) {
      if (dismissedTasks[t.id]) return false;
      if (t.state === 'running') return true;
      var end = Number(t.finished_at) || 0;
      return end > 0 && now - end < 30;
    });
    var existing = {};
    $$('.task-card', box).forEach(function (el) { if (el.dataset.tid) existing[el.dataset.tid] = el; });
    var keep = {};
    visible.forEach(function (t) {
      var id = t.id || 'task';
      keep[id] = true;
      var card = existing[id];
      if (!card) {
        card = document.createElement('div');
        card.className = 'task-card enter';
        card.dataset.tid = id;
        card.title = '点击关闭';
        card.addEventListener('click', function () { dismissTask(id); });
        card.innerHTML = '<div class="task-head"><span class="task-name"></span><span class="task-state"></span></div>' +
          '<div class="task-phase"></div><div class="progress"><i></i></div>' +
          '<div class="task-detail"></div><div class="task-err"></div><div class="task-log"></div>';
        box.appendChild(card);
        // 动画播完就摘掉 enter 类，后续刷新不再重播。
        setTimeout(function () { card.classList.remove('enter'); }, 260);
      }
      var stateCls = t.state === 'failed' ? 'failed' : (t.state === 'done' ? 'done' : '');
      var cls = 'task-card ' + stateCls + (card.classList.contains('enter') ? ' enter' : '');
      if (card.className !== cls) card.className = cls;
      var pct = Math.max(0, Math.min(100, Number(t.percent) || 0));
      setText(card, '.task-name', t.name || '任务');
      setText(card, '.task-state', t.state === 'failed' ? '失败' : (t.state === 'done' ? '完成' : '进行中'));
      setText(card, '.task-phase', t.phase || '');
      var bar = card.querySelector('.progress > i');
      if (bar && bar.style.width !== pct + '%') bar.style.width = pct + '%';
      var detail = t.detail || t.phase || '';
      setText(card, '.task-detail', detail ? detail + ' · ' + Math.round(pct) + '%' : '');
      setText(card, '.task-err', t.error || '');
      var logs = (t.details || []).slice(-4).map(function (d) { return '<div>· ' + esc(d) + '</div>'; }).join('');
      var logEl = card.querySelector('.task-log');
      if (logEl && logEl.dataset.sig !== logs) { logEl.innerHTML = logs; logEl.dataset.sig = logs; }
    });
    Object.keys(existing).forEach(function (id) { if (!keep[id]) existing[id].remove(); });
  }
  function setText(card, sel, text) {
    var el = card.querySelector(sel);
    if (el && el.textContent !== text) el.textContent = text;
  }
  // 定时重绘：结束后 30 秒由下方过滤自动收起，进行中的任务百分比靠 SSE 事件刷新。
  setInterval(renderTaskOverlay, 1000);

  // ---------- 弹窗 ----------
  function modal(title, bodyHtml, footHtml) {
    $('#modalBox').innerHTML =
      '<div class="modal-head">' + esc(title) + '</div>' +
      '<div class="modal-body">' + bodyHtml + '</div>' +
      (footHtml ? '<div class="modal-foot">' + footHtml + '</div>' : '');
    $('#modalMask').classList.remove('hidden');
  }
  function closeModal() { $('#modalMask').classList.add('hidden'); modalCtx = {}; }
  $('#modalMask').addEventListener('click', function (e) { if (e.target === this) closeModal(); });
  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape' && !$('#modalMask').classList.contains('hidden')) closeModal();
  });

  // 危险操作二次确认：默认「取消」
  function confirmDanger(title, message, onYes) {
    modal(title,
      '<div style="line-height:1.7">' + esc(message) + '</div>',
      '<button class="btn" data-act="cancel">取消</button>' +
      '<button class="btn btn-danger" data-act="yes">确认</button>');
    $('#modalBox [data-act="cancel"]').onclick = closeModal;
    $('#modalBox [data-act="yes"]').onclick = function () { closeModal(); onYes(); };
  }

  // ---------- 主题 ----------
  function applyTheme(t) {
    var mode = t === 'auto' ? 'system' : (t || 'system');
    var dark = mode === 'dark' || (mode !== 'light' && !window.matchMedia('(prefers-color-scheme: light)').matches);
    document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
  }
  function cycleTheme() {
    var cur = localStorage.getItem('lansync.theme') || 'system';
    if (cur === 'auto') cur = 'system';
    var next = cur === 'system' ? 'dark' : (cur === 'dark' ? 'light' : 'system');
    themeTouched = true;
    localStorage.setItem('lansync.theme', next);
    applyTheme(next);
    if (state && state.config) state.config.theme = next;
    // 顶栏切换同步写入后端配置，关窗/重启后仍然生效（只提交 theme，不动其他设置）。
    api('/api/settings', { theme: next }).catch(function () {});
    showToast('主题：' + ({ system: '跟随系统', dark: '深色', light: '浅色' }[next]), 'ok');
  }

  // ---------- 导航 ----------
  var pageTitles = {
    home: '总览', folders: '共享文件夹', devices: '设备与共享', history: '同步记录',
    trash: '回收区', conflicts: '冲突副本', settings: '设置', update: '检查更新'
  };
  $('#nav').addEventListener('click', function (e) {
    var btn = e.target.closest('.nav-item');
    if (!btn) return;
    gotoPage(btn.dataset.page);
  });
  function gotoPage(p) {
    // 离开更新页时清掉上次的检查结果，避免切回来看到过期信息。
    if (page === 'update' && p !== 'update') {
      updateUi.checking = false;
      updateUi.resultHtml = '';
      updateUi.applyHidden = true;
      updateUi.checkTask = null;
    }
    if (p === 'settings' && page !== 'settings') settingsShown = false;
    if (p === 'conflicts' && page !== 'conflicts' && typeof confState !== 'undefined') confState.loaded = false;
    page = p;
    $$('.nav-item').forEach(function (b) { b.classList.toggle('active', b.dataset.page === p); });
    $('#pageTitle').textContent = pageTitles[p] || p;
    render();
  }

  // ---------- 通用组件 ----------
  function statCard(label, value, unit, kind) {
    return '<div class="stat ' + (kind || '') + '"><div class="stat-label">' + label + '</div>' +
      '<div class="stat-value">' + value + (unit ? '<span class="unit">' + esc(unit) + '</span>' : '') + '</div></div>';
  }
  function folderStatusPill(s) {
    var map = {
      synced: ['ok', '已同步'], syncing: ['info', '同步中'], pending: ['warn', '待同步'],
      offline: ['off', '离线'], paused: ['off', '已暂停'], error: ['err', '错误'],
      scanning: ['info', '扫描中'], idle: ['off', '空闲']
    };
    var m = map[s] || ['off', s || '未知'];
    return '<span class="pill ' + m[0] + '"><span class="dot"></span>' + m[1] + '</span>';
  }
  function empty(title, sub) {
    return '<div class="empty"><span class="empty-ico">◇</span><div>' + esc(title) + '</div>' +
      (sub ? '<div class="hint">' + esc(sub) + '</div>' : '') + '</div>';
  }
  function option(v, label, cur) {
    return '<option value="' + esc(v) + '"' + (v === cur ? ' selected' : '') + '>' + esc(label) + '</option>';
  }

  // ---------- 总览 ----------
  function renderHome() {
    var d = state.device || {}, st = state.stats || {}, peers = state.peers || [], folders = state.folders || [];
    var online = peers.filter(function (p) { return p.online; }).length;
    var counts = st.counts || {};
    var conflictN = state.conflict_total != null ? state.conflict_total : (state.conflicts || []).length;
    var active = st.active || 0;
    var pct = st.percent || 0;
    var html = '<div class="grid grid-4">' +
      statCard('设备', esc(d.device_name || '本机'), 'v' + esc(d.version || ''), '') +
      statCard('在线设备', online, '/ ' + peers.length + ' 台', online > 0 ? 'ok' : '') +
      statCard('共享文件夹', folders.length, '个', '') +
      statCard('冲突 / 失败', conflictN + ' / ' + (counts.failed || 0), '', (conflictN || counts.failed) ? 'err' : 'ok') +
      '</div>';

    if (active > 0) {
      html += '<div class="card" style="margin-top:16px">' +
        '<div class="card-title">同步进度 <span class="card-sub">' + active + ' 项进行中 · ' + fmtSpeed(st.speed) + '</span></div>' +
        '<div class="progress"><i style="width:' + Math.max(0, Math.min(100, pct)) + '%"></i></div>' +
        '<div class="hint" style="margin-top:8px">' + fmtSize(st.done_bytes) + ' / ' + fmtSize(st.total_bytes) + ' · ' + pct + '%' +
        (st.eta != null ? ' · 剩余约 ' + fmtDur(st.eta) : '') + '</div></div>';
    }

    // 实时传输条目
    var items = state.items || [];
    var activeItems = items.filter(function (it) { return ['queued', 'transferring', 'hashing', 'verifying', 'scanning'].indexOf(it.status) >= 0; });
    if (activeItems.length) {
      html += '<div class="card" style="margin-top:16px"><div class="card-title">正在传输</div><div class="list">' +
        activeItems.slice(0, 12).map(function (it) {
          var p = it.size > 0 ? Math.min(100, (it.done / it.size) * 100) : 0;
          return '<div class="row"><div class="row-main"><div class="row-title">' + esc(it.relpath) + '</div>' +
            '<div class="row-meta">' + esc(it.folder_name || '') + ' · ' + (it.direction === 'up' ? '↑ 上传' : '↓ 下载') +
            ' · ' + esc(it.peer_name || '') + ' · ' + fmtSpeed(it.speed) + '</div>' +
            '<div class="progress" style="margin-top:6px"><i style="width:' + p + '%"></i></div></div>' +
            '<span class="pill info">' + fmtSize(it.done) + '/' + fmtSize(it.size) + '</span></div>';
        }).join('') + '</div></div>';
    }

    html += '<div class="card" style="margin-top:16px"><div class="card-title">共享文件夹 <span class="card-sub">最近同步与状态</span></div>';
    if (!folders.length) html += empty('还没有共享文件夹', '到「共享文件夹」页添加一个吧');
    else html += '<div class="list">' + folders.map(function (f) {
      return rowFolder(f, false);
    }).join('') + '</div>';
    html += '</div>';

    html += '<div class="card" style="margin-top:16px"><div class="card-title">最近同步记录 <span class="card-sub">逐条记录上传 / 下载 / 删除 / 恢复</span>' +
      '<button class="btn btn-sm" id="btnAllHistory" style="margin-left:auto">查看全部</button></div>' +
      historyRows(histState.records.slice(0, 8), true) + '</div>';
    $('#pageBody').innerHTML = html;
    var allBtn = $('#btnAllHistory');
    if (allBtn) allBtn.onclick = function () { gotoPage('history'); };
  }

  function rowFolder(f, withActions) {
    // 已授权设备全量（含离线）显示在这里；没有授权任何设备时明确写“未授权设备”，
    // 不能把“已授权但离线”误写成“暂无授权设备”。
    var auth = f.authorized_peers || (f.matched_peers || []);
    var names = auth.map(function (p) { return p.name || p.device_id; }).filter(Boolean).join('、') || '未授权设备';
    var err = f.error ? '<div class="row-meta" style="color:var(--danger)">' + esc(f.error) + '</div>' : '';
    var actions = '';
    if (withActions) {
      actions = '<div class="row-actions">' +
        '<button class="btn btn-sm" data-fsync="' + esc(f.id) + '" title="立即同步">⟳</button>' +
        '<button class="btn btn-sm" data-ftoggle="' + esc(f.id) + '">' + (f.enabled ? '暂停' : '启用') + '</button>' +
        '<button class="btn btn-sm" data-fedit="' + esc(f.id) + '">编辑</button>' +
        '<button class="btn btn-sm btn-danger" data-fdel="' + esc(f.id) + '">删除</button>' +
        '</div>';
    }
    return '<div class="row"><div class="row-main"><div class="row-title">' + esc(f.name || f.path) + '</div>' +
      '<div class="row-meta">' + esc(f.path) + ' · ' + (f.files || 0) + ' 文件 · ' + fmtSize(f.bytes) + '</div>' +
      '<div class="row-meta">' + esc(names) + ' · 最近同步 ' + fmtTime(f.last_sync) + '</div>' + err + '</div>' +
      folderStatusPill(f.status) + '</div>' + actions;
  }

  // ---------- 共享文件夹 ----------
  function renderFolders() {
    var folders = state.folders || [];
    // 手动地址兜底行的 device_id 为空，不能渲染成复选框（勾选无效）。
    var peers = (state.peers || []).filter(function (p) { return p.device_id; });
    var html = '<div class="card"><div class="card-title">共享文件夹 <span class="card-sub">勾选授权的设备才会同步；新勾选需对方接受邀请</span></div>';
    if (!folders.length) html += empty('还没有共享文件夹', '点击下方按钮添加');
    else html += '<div class="list">' + folders.map(function (f) {
      var row = rowFolder(f, true);
      // 授权勾选区
      var checks = peers.map(function (p) {
        var on = (f.peers || []).indexOf(p.device_id) >= 0;
        var pend = (f.pending_peers || []).indexOf(p.device_id) >= 0;
        return '<label class="pill ' + (on ? 'ok' : (pend ? 'warn' : 'off')) + '" style="cursor:pointer">' +
          '<input type="checkbox" data-fpeer="' + esc(f.id) + '" value="' + esc(p.device_id) + '"' + (on || pend ? ' checked' : '') + '> ' +
          esc(p.name || p.device_id) + (pend ? '（待接受）' : '') + '</label>';
      }).join(' ');
      return row + (peers.length ? '<div class="row-meta" style="padding:0 4px 10px;white-space:normal;display:flex;flex-wrap:wrap;gap:6px;align-items:center">授权设备：' + checks + '</div>' : '');
    }).join('') + '</div>';
    html += '<div class="form-actions"><button class="btn btn-primary" id="btnAddFolder">+ 添加文件夹</button></div></div>';
    $('#pageBody').innerHTML = html;

    $('#btnAddFolder').onclick = openAddFolder;
    $$('[data-fsync]').forEach(function (b) { b.onclick = run(function () { return api('/api/folders/' + encodeURIComponent(b.dataset.fsync) + '/sync', {}).then(function () { showToast('已触发同步', 'ok'); loadState(); }); }); });
    $$('[data-ftoggle]').forEach(function (b) { b.onclick = run(function () {
      var f = folders.filter(function (x) { return x.id === b.dataset.ftoggle; })[0];
      return api('/api/folders/' + encodeURIComponent(b.dataset.ftoggle), { enabled: !f.enabled }, 'PATCH').then(function () { showToast(f.enabled ? '已暂停' : '已启用', 'ok'); loadState(); });
    }); });
    $$('[data-fedit]').forEach(function (b) { b.onclick = function () { openEditFolder(b.dataset.fedit); }; });
    $$('[data-fdel]').forEach(function (b) { b.onclick = function () {
      var f = folders.filter(function (x) { return x.id === b.dataset.fdel; })[0];
      confirmDanger('删除共享文件夹', '确定从同步列表移除「' + (f.name || f.path) + '」吗？磁盘文件不会被删除，只是不再同步。', run(function () {
        return api('/api/folders/' + encodeURIComponent(b.dataset.fdel), undefined, 'DELETE').then(function () { showToast('已移除', 'ok'); loadState(); });
      }));
    }; });
    $$('[data-fpeer]').forEach(function (c) { c.onchange = run(function () {
      var fid = c.dataset.fpeer;
      // 从当前 DOM 收集该文件夹的全部勾选状态（避免快速连点/state 过期丢失）。
      var boxes = $$('[data-fpeer]').filter(function (x) { return x.dataset.fpeer === fid; });
      var desired = boxes.filter(function (x) { return x.checked; }).map(function (x) { return x.value; });
      var folder = (state.folders || []).filter(function (x) { return x.id === fid; })[0];
      var removed = ((folder && folder.peers) || []).filter(function (id) { return desired.indexOf(id) < 0; });
      return api('/api/folders/' + encodeURIComponent(fid), { peers: desired }, 'PATCH').then(function () {
        if (removed.length) {
          var names = removed.map(function (id) {
            var p = (state.peers || []).filter(function (x) { return x.device_id === id; })[0];
            return p ? (p.name || id) : id;
          }).join('、');
          showToast('已取消对 ' + names + ' 的授权', 'ok');
        } else {
          showToast('授权已更新', 'ok');
        }
        setTimeout(loadState, 300);
      });
    }); });
  }

  function openAddFolder() {
    modal('添加共享文件夹',
      '<div class="field"><label>文件夹名称（可选）</label><input class="input" id="afName" placeholder="留空则用目录名"></div>' +
      '<div class="field"><label>本地路径</label><input class="input" id="afPath" placeholder="如 D:\\共享文件夹"></div>' +
      '<div id="afBrowse" class="card" style="margin-top:8px;padding:12px"></div>',
      '<button class="btn" data-act="cancel">取消</button><button class="btn btn-primary" data-act="add">添加</button>');
    $('#modalBox [data-act="cancel"]').onclick = closeModal;
    $('#modalBox [data-act="add"]').onclick = run(function () {
      var path = $('#afPath').value.trim();
      if (!path) { showToast('请输入路径', 'warn'); return; }
      var name = $('#afName').value.trim();
      return api('/api/folders', { path: path, name: name || null }).then(function () { closeModal(); showToast('文件夹已添加', 'ok'); loadState(); });
    });
    browseInto($('#afBrowse'), '');
  }

  function browseInto(container, path) {
    container.innerHTML = '<div class="hint">正在读取目录…</div>';
    api('/api/browse' + (path ? '?path=' + encodeURIComponent(path) : '')).then(function (j) {
      var l = j.listing || {};
      if (l.error) {
        container.innerHTML = '<div class="hint" style="color:var(--danger)">读取失败：' + esc(l.error) + '</div>';
        return;
      }
      var html = '<div class="row-meta" style="margin-bottom:8px">当前：' + esc(l.path || '此电脑') + '</div>' +
        '<div class="row-meta" style="margin-bottom:8px"><button class="btn btn-sm" data-browse="' + esc(l.parent || '') + '">↑ 上级</button></div>' +
        '<div class="list">';
      (l.drives || []).forEach(function (d) { html += '<div class="row"><div class="row-main"><button class="btn btn-sm" data-browse="' + esc(d.path || d) + '">' + esc(d.name || d) + '</button></div></div>'; });
      (l.dirs || []).forEach(function (dd) { html += '<div class="row"><div class="row-main"><button class="btn btn-sm" data-browse="' + esc(dd.path) + '">' + esc(dd.name) + '</button></div></div>'; });
      if (!(l.drives || []).length && !(l.dirs || []).length) html += '<div class="hint">这个目录下没有子文件夹</div>';
      html += '</div>';
      container.innerHTML = html;
      $$('[data-browse]', container).forEach(function (b) {
        b.onclick = function () {
          var p = b.dataset.browse;
          $('#afPath').value = p;
          browseInto(container, p);
        };
      });
    }).catch(function (e) { container.innerHTML = '<div class="hint">读取失败：' + esc(e.message) + '</div>'; });
  }

  function openEditFolder(id) {
    var f = (state.folders || []).filter(function (x) { return x.id === id; })[0];
    if (!f) return;
    modal('编辑共享文件夹',
      '<div class="field"><label>名称</label><input class="input" id="efName" value="' + esc(f.name || '') + '"></div>' +
      '<div class="field"><label>路径</label><input class="input" value="' + esc(f.path) + '" disabled></div>',
      '<button class="btn" data-act="cancel">取消</button><button class="btn btn-primary" data-act="save">保存</button>');
    $('#modalBox [data-act="cancel"]').onclick = closeModal;
    $('#modalBox [data-act="save"]').onclick = run(function () {
      return api('/api/folders/' + encodeURIComponent(id), { name: $('#efName').value.trim() }, 'PATCH').then(function () { closeModal(); showToast('已保存', 'ok'); loadState(); });
    });
  }

  // ---------- 设备与共享 ----------
  function sentPairHtml(s) {
    var sas = s && s.sas ? String(s.sas) : '';
    return '<div style="text-align:right"><span class="pill warn">等待对方确定</span>' +
      (sas
        ? '<div class="sas-code" data-sas-code="' + esc(sas) + '" style="font-size:20px;font-weight:700;letter-spacing:3px;font-family:monospace;margin-top:4px">' + esc(sas) + '</div>' +
          '<div class="row-meta">把 6 位配对码告诉对方</div>'
        : '') + '</div>';
  }
  // sent_pair_requests 的 address 是纯 IP、port 单独下发；手动行的 address 可能是 IP:端口。
  // 按 device_id 或规范化后的「IP:端口」匹配，避免一边有端口一边没端口导致永远匹配不上。
  function sentMatches(s, deviceId, base, addr, entryRaw) {
    if (!s) return false;
    if (s.device_id && deviceId && s.device_id === deviceId) return true;
    var sa = String(s.address || '');
    var sp = Number(s.port || 0);
    var saHost = sa.replace(/:\d+$/, '');
    var list = [base, addr, entryRaw];
    for (var i = 0; i < list.length; i++) {
      var c = list[i];
      if (!c) continue;
      if (sa && c === sa) return true;
      if (sp > 0 && saHost && c === (saHost + ':' + sp)) return true;
    }
    return !!(entryRaw && s.device_name && s.device_name === entryRaw);
  }
  function renderDevices() {
    var peers = state.peers || [], offers = state.share_offers || [], cfg = state.config || {};
    var incoming = state.pair_requests || [], sent = state.sent_pair_requests || [];
    var html = '';

    // 别人发来的配对请求排在最前：必须输入对方屏幕上的 6 位配对码后点确定才生效。
    if (incoming.length) {
      html += '<div class="card"><div class="card-title">配对请求 <span class="card-sub">输入对方屏幕上的 6 位配对码，一致才能配对</span></div><div class="list">' +
        incoming.map(function (r) {
          var shortId = String(r.device_id || '').slice(0, 8);
          return '<div class="row"><div class="row-main"><div class="row-title">' + esc(r.device_name) + ' 请求加入同步群组' +
            (shortId ? ' <span class="rec-meta">#' + esc(shortId) + '</span>' : '') + '</div>' +
            '<div class="row-meta">' + esc(r.address) + ' · ' + fmtTime(r.created_at) + '</div></div>' +
            '<div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap">' +
            '<input class="input pair-sas-input" data-pair-code="' + esc(r.request_id) + '" inputmode="numeric" maxlength="6" autocomplete="off" placeholder="6位配对码" style="width:112px">' +
            '<button class="btn btn-sm btn-primary" data-accept-pair="' + esc(r.request_id) + '">确定</button>' +
            '<button class="btn btn-sm" data-reject-pair="' + esc(r.request_id) + '">忽略</button></div></div>';
        }).join('') + '</div></div>';
    }

    html += '<div class="card"' + (incoming.length ? ' style="margin-top:16px"' : '') + '><div class="card-title">已发现设备 <span class="card-sub">同一局域网内的 LanSync 会自动出现</span></div>';
    var manual = cfg.manual_peers || [];
    if (!peers.length && !manual.length) html += empty('还没有发现设备', '同一局域网会自动出现；找不到就用下方「手动添加对端」');
    else {
      html += '<div class="list">';
      peers.forEach(function (p) {
        // 后端 address 可能已含端口（如 127.0.0.1:18788），不要重复拼 port。
        var base = p.address || '';
        var addr = base.indexOf(':') >= 0 ? base : (base + ':' + (p.port || ''));
        // 手动对端的 entry 必须是 manual_peers 里的原始字符串（后端按它定位删除）。
        // 只做精确匹配，不用子串匹配，避免 10.26.0.5 误伤 10.26.0.50。
        var manualEntry = null;
        manual.forEach(function (m) { if (!manualEntry && (m === base || m === addr)) manualEntry = m; });
        var sentReq = null;
        sent.forEach(function (s) {
          if (!sentReq && sentMatches(s, p.device_id, base, addr, '')) sentReq = s;
        });
        var waiting = !!sentReq;
        // 配对等待期间预配对握手失败（口令尚未协商一致）属正常过渡态，不挂红字误导用户；
        // 手动占位行优先显示刚 TCP 核验到的对方设备名，而不是泛泛的「手动设备」。
        var err = (p.last_error && !waiting) ? '<div class="row-meta" style="color:var(--danger)">' + esc(p.last_error) + '</div>' : '';
        var rowTitle = (waiting && sentReq && sentReq.device_name) ? sentReq.device_name : (p.name || p.device_id);
        var action = '';
        if (p.manual && !p.device_id) {
          action = waiting
            ? sentPairHtml(sentReq)
            : '<button class="btn btn-sm btn-primary" data-pair-addr="' + esc(addr) + '">一键配对</button>';
        } else if (p.device_id && !p.paired) {
          action = waiting
            ? sentPairHtml(sentReq)
            : '<button class="btn btn-sm btn-primary" data-pair="' + esc(p.device_id) + '">配对</button>';
        } else if (p.paired) {
          action = '<span class="pill ok"><span class="dot"></span>' + (p.online ? '在线' : '已配对') + '</span>';
        } else {
          action = '<span class="pill off"><span class="dot"></span>离线</span>';
        }
        var shortId = String(p.device_id || '').slice(0, 8);
        // 两个地址放在同一行，各自按后端给出的来源标注局域网/远程；实际同步用局域网那条。
        // alt_remote 由后端随备用地址一起下发，不能靠主地址取反（同类来源换地址时主备可能同属局域网）。
        var altRemote = p.alt_remote !== undefined ? !!p.alt_remote : !!p.remote;
        var lines = '<div class="row-meta addr-line"><span class="pill ' + (p.remote ? 'info' : 'ok') + '">' +
          (p.remote ? '远程' : '局域网') + '</span> ' + esc(addr) +
          (p.alt_address
            ? ' &nbsp; <span class="pill ' + (altRemote ? 'info' : 'ok') + '">' +
              (altRemote ? '远程' : '局域网') + '</span> ' + esc(p.alt_address) +
              (p.alt_port ? ':' + p.alt_port : '')
            : '') + '</div>';
        lines += '<div class="row-meta">' + fmtTime(p.last_seen) + '</div>';
        html += '<div class="row"><div class="row-main"><div class="row-title">' + esc(rowTitle) +
          (shortId ? ' <span class="rec-meta">#' + esc(shortId) + '</span>' : '') + '</div>' +
          lines + err + '</div>' +
          action +
          (manualEntry !== null
            ? '<button class="btn btn-sm btn-danger" data-delpeer="' + esc(manualEntry) + '">移除</button>'
            : (p.device_id
              ? '<button class="btn btn-sm btn-danger" data-deldev="' + esc(p.device_id) + '" title="解除绑定并移除这台设备">移除</button>'
              : '')) + '</div>';
      });
      // 手动添加但还没握手的对端也列出来，允许移除
      manual.forEach(function (m) {
        if (peers.some(function (p) {
          var b = p.address || '';
          var a = b.indexOf(':') >= 0 ? b : (b + ':' + (p.port || ''));
          return b === m || a === m;
        })) return;
        var mSent = null;
        sent.forEach(function (s) { if (!mSent && sentMatches(s, '', m, m, m)) mSent = s; });
        var mWait = !!mSent;
        html += '<div class="row"><div class="row-main"><div class="row-title">' + esc(m) + ' <span class="pill info">远程</span></div>' +
          '<div class="row-meta">手动添加 · 等待握手</div></div>' +
          (mWait
            ? sentPairHtml(mSent)
            : '<button class="btn btn-sm btn-primary" data-pair-addr="' + esc(m) + '">一键配对</button>') +
          '<button class="btn btn-sm btn-danger" data-delpeer="' + esc(m) + '">移除</button></div>';
      });
      html += '</div>';
    }
    html += '<div class="form-actions"><button class="btn" id="btnAddPeer">+ 手动添加对端</button></div></div>';

    html += '<div class="card" style="margin-top:16px"><div class="card-title">共享邀请 <span class="card-sub">其他设备邀请你共享文件夹</span></div>';
    if (!offers.length) html += empty('没有待处理的邀请');
    else html += '<div class="list">' + offers.map(function (o) {
      return '<div class="row"><div class="row-main"><div class="row-title">' + esc(o.name || '共享邀请') + '</div>' +
        '<div class="row-meta">来自 ' + esc(o.peer_name || o.peer_id || '') + ' · ' + (o.peer_online ? '在线' : '离线') + ' · ' + fmtTime(o.created_at) + '</div></div>' +
        '<button class="btn btn-sm btn-primary" data-accept="' + encodeURIComponent(o.folder_id || '') + '|' + encodeURIComponent(o.peer_id || '') + '">接受</button>' +
        '<button class="btn btn-sm" data-reject="' + encodeURIComponent(o.folder_id || '') + '|' + encodeURIComponent(o.peer_id || '') + '">拒绝</button></div>';
    }).join('') + '</div>';
    html += '</div>';

    // SSE 会周期性重建本页：保留正在输入的 6 位配对码与焦点，绝不把输入清空。
    var savedCodes = {}, focusedCodeId = null, focusedPos = null;
    $$('#pageBody [data-pair-code]').forEach(function (el) {
      var rid = el.getAttribute('data-pair-code');
      savedCodes[rid] = el.value;
      if (document.activeElement === el) {
        focusedCodeId = rid;
        try { focusedPos = el.selectionStart; } catch (_) { focusedPos = null; }
      }
    });
    $('#pageBody').innerHTML = html;
    $$('#pageBody [data-pair-code]').forEach(function (el) {
      var rid = el.getAttribute('data-pair-code');
      if (Object.prototype.hasOwnProperty.call(savedCodes, rid)) el.value = savedCodes[rid];
      if (focusedCodeId !== null && rid === focusedCodeId) {
        el.focus();
        try { if (focusedPos !== null) el.setSelectionRange(focusedPos, focusedPos); } catch (_) {}
      }
    });

    $$('[data-pair]').forEach(function (b) { b.onclick = run(function () {
      var btn = b; btn.disabled = true; btn.textContent = '核验中…';
      return api('/api/pair/request', { device_id: b.dataset.pair }).then(function () {
        loadState();
      }).finally(function () { btn.disabled = false; btn.textContent = '配对'; });
    }); });
    $$('[data-pair-addr]').forEach(function (b) { b.onclick = run(function () {
      var btn = b; btn.disabled = true; btn.textContent = '连接中…';
      return api('/api/pair/request', { address: b.dataset.pairAddr }).then(function () {
        loadState();
      }).finally(function () { btn.disabled = false; btn.textContent = '一键配对'; });
    }); });
    $$('[data-accept-pair]').forEach(function (b) { b.onclick = run(function () {
      var rid = b.dataset.acceptPair;
      var input = null;
      $$('#pageBody [data-pair-code]').forEach(function (el) { if (el.getAttribute('data-pair-code') === rid) input = el; });
      var code = input ? input.value.trim() : '';
      if (!/^\d{6}$/.test(code)) {
        showToast('请输入对方屏幕上显示的 6 位配对码', 'warn');
        if (input) input.focus();
        return;
      }
      var btn = b; btn.disabled = true; btn.textContent = '确认中…';
      return api('/api/pair/accept', { request_id: rid, code: code }).then(function () {
        showToast('配对成功，可在「共享文件夹」勾选设备授权同步', 'ok'); loadState();
      }).catch(function (e) {
        showToast('配对未完成：' + e.message, 'err');
        if (e.message && e.message.indexOf('作废') >= 0) loadState();
        else if (input) input.focus();
      }).finally(function () { btn.disabled = false; btn.textContent = '确定'; });
    }); });
    $$('[data-reject-pair]').forEach(function (b) { b.onclick = run(function () {
      return api('/api/pair/reject', { request_id: b.dataset.rejectPair }).then(function () {
        showToast('已忽略配对请求', 'ok'); loadState();
      });
    }); });
    $('#btnAddPeer').onclick = function () {
      modal('手动添加对端',
        '<div class="field"><label>对端 IP 地址</label><input class="input" id="peerAddr" placeholder="如 10.26.0.5 或 192.168.1.20"></div>' +
        '<div class="hint">只填 IP，端口默认用 8788；添加后点「一键配对」，对方点「确定」即可。</div>',
        '<button class="btn" data-act="cancel">取消</button><button class="btn btn-primary" data-act="add">添加</button>');
      $('#modalBox [data-act="cancel"]').onclick = closeModal;
      $('#modalBox [data-act="add"]').onclick = run(function () {
        var a = $('#peerAddr').value.trim().replace(/^https?:\/\//, '').replace(/\/+$/, '');
        if (!a) { showToast('请输入对方 IP 地址', 'warn'); return; }
        return api('/api/peers', { address: a }).then(function () { closeModal(); showToast('已添加对端', 'ok'); loadState(); });
      });
    };
    $$('[data-delpeer]').forEach(function (b) { b.onclick = run(function () {
      return api('/api/peers?entry=' + encodeURIComponent(b.dataset.delpeer), undefined, 'DELETE')
        .then(function () { showToast('已移除对端', 'ok'); loadState(); });
    }); });
    $$('[data-deldev]').forEach(function (b) { b.onclick = function () {
      confirmDanger('移除设备', '确定移除这台设备吗？将解除身份绑定与共享授权；如果是对方重装了软件，移除后让对方重新配对即可。', run(function () {
        return api('/api/peers?device_id=' + encodeURIComponent(b.dataset.deldev), undefined, 'DELETE')
          .then(function () { showToast('已移除设备', 'ok'); loadState(); });
      }));
    }; });
    $$('[data-accept]').forEach(function (b) { b.onclick = function () {
      var parts = b.dataset.accept.split('|');
      var fid = decodeURIComponent(parts[0]), pid = decodeURIComponent(parts[1]);
      var hasFolder = (state.folders || []).some(function (f) { return f.id === fid; });
      if (hasFolder) {
        run(function () {
          return api('/api/shares/accept', { folder_id: fid, peer_id: pid }).then(function () { showToast('已接受邀请', 'ok'); loadState(); });
        })();
        return;
      }
      var offer = (state.share_offers || []).filter(function (o) { return o.folder_id === fid && o.peer_id === pid; })[0] || {};
      modal('接受共享邀请',
        '<div class="field"><label>文件夹名称</label><input class="input" id="asName" value="' + esc(offer.name || '') + '"></div>' +
        '<div class="field"><label>保存位置（留空自动保存到数据目录旁的 shared 文件夹）</label><input class="input" id="asPath" placeholder="留空自动选择"></div>' +
        '<div class="hint">对方文件夹里的文件会下载到这里。</div>',
        '<button class="btn" data-act="cancel">取消</button><button class="btn btn-primary" data-act="ok">接受并保存</button>');
      $('#modalBox [data-act="cancel"]').onclick = closeModal;
      $('#modalBox [data-act="ok"]').onclick = run(function () {
        var path = $('#asPath').value.trim();
        var name = $('#asName').value.trim();
        var body = { folder_id: fid, peer_id: pid };
        if (path) body.path = path;
        if (name) body.name = name;
        return api('/api/shares/accept', body).then(function () { closeModal(); showToast('已接受邀请', 'ok'); loadState(); });
      });
    }; });
    $$('[data-reject]').forEach(function (b) { b.onclick = run(function () {
      var parts = b.dataset.reject.split('|');
      return api('/api/shares/reject', { folder_id: decodeURIComponent(parts[0]), peer_id: decodeURIComponent(parts[1]) }).then(function () { showToast('已拒绝邀请', 'ok'); loadState(); });
    }); });
  }

  // ---------- 回收区 ----------
  function renderTrash() {
    // SSE 刷新会反复触发本函数：已有列表时不要重建骨架，避免每 10 秒闪一下“正在加载”。
    if (!$('#trashList')) {
      $('#pageBody').innerHTML = '<div class="card"><div class="card-title">回收区 <span class="card-sub">被删除的文件可在这里恢复，保留一段时间</span></div>' +
        '<div id="trashList">' + empty('正在加载回收区…') + '</div>' +
        '<div class="form-actions"><button class="btn btn-danger" id="btnClearTrash">清空回收区</button></div></div>';
    }
    var seq = ++trashSeq;
    api('/api/trash').then(function (j) {
      if (seq !== trashSeq || page !== 'trash') return; // 忽略过期响应/切页后的回调
      var listEl = $('#trashList');
      if (!listEl) return;
      var rows = j.entries || [];
      if (!rows.length) { listEl.innerHTML = empty('回收区是空的', '被删除的文件会在这里保留一段时间，可恢复'); return; }
      var relTotals = {}, relSeen = {};
      rows.forEach(function (r) { relTotals[r.relpath] = (relTotals[r.relpath] || 0) + 1; });
      listEl.innerHTML = '<div class="list">' + rows.map(function (t) {
        var key = encodeURIComponent(t.folder_id) + '|' + encodeURIComponent(String(t.stamp)) + '|' + encodeURIComponent(t.relpath);
        relSeen[t.relpath] = (relSeen[t.relpath] || 0) + 1;
        // 同秒同名多份时明确标出序号并说明最新删除的排最前，避免用户误恢复成旧版本。
        var dupNote = relTotals[t.relpath] > 1 ? ' · 同名第 ' + relSeen[t.relpath] + '/' + relTotals[t.relpath] + ' 份（新的在前）' : '';
        return '<div class="row"><div class="row-main"><div class="row-title">' + esc(t.relpath) + '</div>' +
          '<div class="row-meta">' + esc(t.folder_name || '') + ' · ' + fmtSize(t.size) + ' · 删除于 ' + fmtTime(t.deleted_at) + dupNote + '</div></div>' +
          '<button class="btn btn-sm btn-primary" data-restore="' + key + '">恢复</button>' +
          '<button class="btn btn-sm btn-danger" data-deltrash="' + key + '">删除</button></div>';
      }).join('') + '</div>';
      $$('[data-restore]').forEach(function (b) { b.onclick = run(function () {
        var p = b.dataset.restore.split('|');
        return api('/api/trash/restore', { folder_id: decodeURIComponent(p[0]), stamp: decodeURIComponent(p[1]), relpath: decodeURIComponent(p[2]) })
          .then(function () { showToast('已恢复', 'ok'); renderTrash(); loadState(); });
      }); });
      $$('[data-deltrash]').forEach(function (b) { b.onclick = function () {
        confirmDanger('永久删除', '确定永久删除这条回收区记录吗？此操作不可撤销。', run(function () {
          var p = b.dataset.deltrash.split('|');
          return api('/api/trash/delete', { folder_id: decodeURIComponent(p[0]), stamp: decodeURIComponent(p[1]), relpath: decodeURIComponent(p[2]) })
            .then(function () { showToast('已删除', 'ok'); renderTrash(); });
        }));
      }; });
    }).catch(function (e) {
      if (seq !== trashSeq || page !== 'trash') return;
      var listEl = $('#trashList');
      if (listEl) listEl.innerHTML = empty('加载失败：' + e.message);
    });
    var clearBtn = $('#btnClearTrash');
    if (clearBtn) clearBtn.onclick = function () {
      confirmDanger('清空回收区', '确定清空整个回收区吗？所有文件将无法恢复，此操作不可撤销。', run(function () {
        return api('/api/trash/clear', {}).then(function (j) { showToast('已清空 ' + (j.removed || 0) + ' 条', 'ok'); renderTrash(); });
      }));
    };
  }

  // ---------- 冲突副本 ----------
  var confState = { rows: [], total: 0, loaded: false, loading: false, seq: 0, promise: null };
  function loadConflicts(append, force) {
    if (confState.loading && !force) return confState.promise || Promise.resolve();
    confState.loading = true;
    var limit = append ? 100 : Math.min(5000, Math.max(100, confState.rows.length || 100));
    var offset = append ? confState.rows.length : 0;
    var seq = ++confState.seq;
    confState.promise = api('/api/conflicts?limit=' + limit + '&offset=' + offset).then(function (j) {
      if (seq !== confState.seq) return;
      var batch = j.conflicts || [];
      confState.rows = append ? confState.rows.concat(batch) : batch;
      confState.total = j.total != null ? Number(j.total) : confState.rows.length;
      confState.loaded = true;
    }).finally(function () {
      if (seq === confState.seq) {
        confState.loading = false;
        confState.promise = null;
      }
    });
    return confState.promise;
  }
  function confListHtml() {
    var rows = confState.rows || [];
    var html = '<div class="rec-meta" style="margin-bottom:8px">共 ' + confState.total + ' 条' +
      (rows.length < confState.total ? '，已显示 ' + rows.length + ' 条' : '') + '</div>';
    if (!rows.length) {
      html += empty('没有冲突副本', '两端同时改同一文件时才会产生');
    } else {
      html += '<div class="list">' + rows.map(function (c) {
        var meta = [];
        if (c.conflict_path) meta.push('副本：' + c.conflict_path);
        if (c.created_at) meta.push('时间：' + fmtTime(c.created_at));
        if (c.peer_device) meta.push('来源：' + c.peer_device);
        return '<div class="row"><div class="row-main"><div class="row-title">' + esc(c.relpath || c.path || c.name) + '</div>' +
          '<div class="row-meta addr-line">' + esc(folderName(c.folder_id)) + (meta.length ? ' · ' + esc(meta.join(' · ')) : '') + '</div></div>' +
          '<button class="btn btn-sm" data-resolve="' + esc(c.id) + '">标记已处理</button></div>';
      }).join('') + '</div>';
    }
    if (rows.length < confState.total) {
      html += '<div class="form-actions"><button class="btn btn-sm" id="btnConfMore">加载更多（已显示 ' + rows.length + ' / 共 ' + confState.total + ' 条）</button></div>';
    }
    return html;
  }
  function bindConflictActions() {
    var more = $('#btnConfMore');
    if (more) more.onclick = function () {
      var btn = more; btn.disabled = true; btn.textContent = '加载中…';
      loadConflicts(true).then(function () { if (page === 'conflicts') renderConflicts(); })
        .catch(function (e) { showToast('加载失败：' + e.message, 'err'); })
        .finally(function () {
          var cur = $('#btnConfMore');
          if (cur) cur.disabled = false;
          btn.disabled = false;
          if (cur && cur.textContent === '加载中…') cur.textContent = '加载更多';
          btn.textContent = btn.textContent === '加载中…' ? '加载更多' : btn.textContent;
        });
    };
    $$('[data-resolve]').forEach(function (b) { b.onclick = run(function () {
      return api('/api/conflicts/resolve', { id: parseInt(b.dataset.resolve, 10) }).then(function () {
        showToast('已标记处理', 'ok'); loadState();
        // force=true：不能被在途的「加载更多」请求吞掉这次刷新（旧响应也会被 seq 丢弃）。
        return loadConflicts(false, true).then(function () { if (page === 'conflicts') renderConflicts(); });
      });
    }); });
  }
  function renderConflicts() {
    // SSE 刷新不闪「正在加载」骨架：复用列表容器，仅在总数变化或首次进入时重新拉取。
    if (!$('#confCard')) {
      $('#pageBody').innerHTML = '<div class="card" id="confCard"><div class="card-title">冲突副本 <span class="card-sub">双方同时修改同一文件时保留的副本，内容不会丢</span></div>' +
        '<div id="confListWrap">' + (confState.loaded ? confListHtml() : empty('正在加载冲突副本…', '')) + '</div></div>';
    }
    if (confState.loaded) {
      var w = $('#confListWrap');
      if (w) w.innerHTML = confListHtml();
      bindConflictActions();
    }
    var badgeTotal = state && state.conflict_total != null ? Number(state.conflict_total) : null;
    var needLoad = !confState.loaded || (badgeTotal !== null && badgeTotal !== confState.total);
    if (needLoad && !confState.loading) {
      loadConflicts(false).then(function () {
        if (page !== 'conflicts') return;
        var box = $('#confListWrap');
        if (box) box.innerHTML = confListHtml();
        bindConflictActions();
      }).catch(function (e) {
        if (page === 'conflicts' && $('#confListWrap')) $('#confListWrap').innerHTML = empty('加载失败：' + e.message);
      });
    }
  }

  // ---------- 同步记录 ----------
  var DIR_INFO = {
    up: ['up', '↑ 上传'], down: ['down', '↓ 下载'],
    delete: ['delete', '✕ 删除'], restore: ['restore', '↺ 恢复']
  };
  function dirTag(dir) {
    var m = DIR_INFO[dir] || ['', esc(dir || '其他')];
    return '<span class="dir-tag ' + m[0] + '">' + m[1] + '</span>';
  }
  function folderName(id) {
    var f = (state.folders || []).filter(function (x) { return x.id === id; })[0];
    return f ? (f.name || f.path || id) : (id || '—');
  }
  function historyRows(rows, showFolder) {
    if (!rows.length) return empty('还没有同步记录', '同步、删除或恢复文件后，这里会逐条显示');
    return '<div class="table-scroll"><table class="rec-table"><thead><tr>' +
      '<th>时间</th><th>类型</th><th>文件 / 目录</th>' +
      (showFolder ? '<th>共享文件夹</th>' : '') +
      '<th>大小</th><th>说明</th></tr></thead><tbody>' +
      rows.map(function (r) {
        var extra = r.status === 'local-tombstone' ? ' · 本地检测' : '';
        return '<tr><td class="rec-time">' + fmtTime(r.ts) + '</td>' +
          '<td>' + dirTag(r.direction) + '</td>' +
          '<td class="rec-path">' + esc(r.relpath) + '</td>' +
          (showFolder ? '<td class="rec-meta">' + esc(folderName(r.folder_id)) + '</td>' : '') +
          '<td class="rec-size">' + (r.size > 0 ? fmtSize(r.size) : '—') + '</td>' +
          '<td class="rec-meta">' + esc(r.detail || '—') + esc(extra) + '</td></tr>';
      }).join('') + '</tbody></table></div>';
  }
  async function loadHistory(force, silent) {
    var now = Date.now();
    if (!force && now - histState.lastLoad < 2000) return;
    histState.lastLoad = now;
    var seq = ++histState.seq;
    try {
      var j = await api('/api/history?limit=' + histState.limit);
      if (seq !== histState.seq) return;
      histState.records = j.records || [];
      histState.total = j.total != null ? Number(j.total) : histState.records.length;
    } catch (_) { return; }
    if (!silent) {
      if (page === 'history') renderHistory();
      else if (page === 'home') renderHome();
    }
  }
  function historyFiltered() {
    var q = histState.q.trim().toLowerCase();
    return histState.records.filter(function (r) {
      if (histState.dir !== 'all' && r.direction !== histState.dir) return false;
      if (histState.folder && r.folder_id !== histState.folder) return false;
      if (q && String(r.relpath || '').toLowerCase().indexOf(q) < 0
        && String(r.detail || '').toLowerCase().indexOf(q) < 0) return false;
      return true;
    });
  }
  function histTableHtml() {
    var rows = historyFiltered();
    var shown = Math.min(rows.length, histState.shown);
    var canMoreShown = rows.length > shown;
    var canLoadMore = histState.records.length < histState.total && histState.limit < 5000;
    var html = '<div class="rec-meta" style="margin-bottom:8px">共 ' + rows.length + ' 条' +
      (rows.length > shown ? '，显示最近 ' + shown + ' 条' : '') +
      (histState.total > histState.records.length ? '（已加载最近 ' + histState.records.length + ' 条 / 共 ' + histState.total + ' 条）' : '') +
      '</div>';
    if (!rows.length) {
      html += histState.records.length
        ? empty('没有匹配的记录', '换个筛选条件或关键字试试')
        : empty('还没有同步记录', '同步、删除或恢复文件后，这里会逐条显示');
    } else {
      html += historyRows(rows.slice(0, shown), true);
    }
    if (canMoreShown || canLoadMore) {
      html += '<div class="form-actions"><button class="btn btn-sm" id="btnHistMore">' +
        (canMoreShown ? '再显示 100 条' : '加载更多记录') + '</button></div>';
    }
    return html;
  }
  function bindHistMore() {
    var more = $('#btnHistMore');
    if (!more) return;
    more.onclick = run(function () {
      var rows = historyFiltered();
      if (rows.length > histState.shown) {
        histState.shown += 100;
        $('#histTableWrap').innerHTML = histTableHtml();
        bindHistMore();
        return;
      }
      histState.limit = Math.min(5000, histState.limit + 500);
      histState.shown += 100;
      return loadHistory(true).then(function () { if (page === 'history') renderHistory(); });
    });
  }
  function renderHistory() {
    var all = histState.records;
    var count = function (d) {
      return all.filter(function (r) { return d === 'all' || r.direction === d; }).length;
    };
    var chips = [['all', '全部'], ['up', '↑ 上传'], ['down', '↓ 下载'], ['delete', '✕ 删除'], ['restore', '↺ 恢复']];
    var folders = state.folders || [];
    // 文件夹被删除后清掉失效筛选，避免列表卡在旧 folder_id 永远 0 条。
    if (histState.folder && !folders.some(function (f) { return f.id === histState.folder; })) {
      histState.folder = '';
    }
    var html = '<div class="grid grid-4">' +
      statCard('记录总数', histState.total, '条', '') +
      statCard('上传', count('up'), '次', '') +
      statCard('下载', count('down'), '次', '') +
      statCard('删除 / 恢复', count('delete') + ' / ' + count('restore'), '', '') +
      '</div>';
    html = '<div id="histStatsWrap">' + html + '</div>' +
      '<div class="card" style="margin-top:16px">' +
      '<div class="card-title">同步记录 <span class="card-sub">每次上传、下载、删除、恢复都有明细，最多保留最近 5000 条</span></div>' +
      '<div class="chips">' + chips.map(function (c) {
        return '<button class="chip' + (histState.dir === c[0] ? ' active' : '') + '" data-hdir="' + c[0] + '">' + c[1] + ' ' + count(c[0]) + '</button>';
      }).join('') + '</div>' +
      '<div class="toolbar">' +
      '<input class="input" id="histSearch" placeholder="搜索文件名或来源设备…" value="' + esc(histState.q) + '">' +
      '<select class="select" id="histFolder"><option value="">全部文件夹</option>' +
      folders.map(function (f) { return option(f.id, f.name || f.path, histState.folder); }).join('') + '</select>' +
      '<button class="btn btn-sm" id="btnHistRefresh">刷新</button>' +
      '<button class="btn btn-sm" id="btnHistCsv">导出 CSV</button></div>' +
      '<div id="histTableWrap">' + histTableHtml() + '</div></div>';
    var logs = (state.logs || []).slice(-80).reverse();
    html += '<div class="card" style="margin-top:16px"><div class="card-title">运行日志 <span class="card-sub">最近 80 条，已自动脱敏</span>' +
      '<button class="btn btn-sm" id="btnExportLog2" style="margin-left:auto">导出全部日志</button></div>' +
      (logs.length ? '<div class="log-view">' + logs.map(function (l) {
        var lv = String(l.level || 'INFO');
        var cls = lv === 'ERROR' || lv === 'WARNING' ? 'err' : '';
        return '<div class="log-line ' + cls + '"><span class="rec-time">' + fmtTime(l.time) + '</span>' +
          '<span class="log-lvl">' + esc(lv) + '</span><span class="log-msg">' + esc(l.message || '') + '</span></div>';
      }).join('') + '</div>' : empty('暂无运行日志')) + '</div>';
    $('#pageBody').innerHTML = html;

    $('#btnExportLog2').onclick = run(function () {
      return api('/api/logs/export', {}).then(function (j) { showToast('日志已导出：' + (j.path || ''), 'ok'); });
    });

    $$('[data-hdir]').forEach(function (b) { b.onclick = function () {
      histState.dir = b.dataset.hdir;
      $$('[data-hdir]').forEach(function (x) { x.classList.toggle('active', x.dataset.hdir === histState.dir); });
      $('#histTableWrap').innerHTML = histTableHtml();
      bindHistMore();
    }; });
    $('#histFolder').onchange = function () {
      histState.folder = this.value;
      $('#histTableWrap').innerHTML = histTableHtml();
      bindHistMore();
    };
    // 搜索只更新表格区域，不重建输入框：否则中文输入法组词会被打断。
    var hFolder = $('#histFolder');
    hFolder.dataset.foldersSig = JSON.stringify(folders.map(function (f) { return f.id; }));
    $('#histSearch').oninput = function () {
      histState.q = this.value;
      $('#histTableWrap').innerHTML = histTableHtml();
      bindHistMore();
    };
    $('#btnHistRefresh').onclick = run(function () { return loadHistory(true); });
    $('#btnHistCsv').onclick = function () {
      var rows = historyFiltered();
      var csv = '﻿时间,类型,文件/目录,共享文件夹,大小,说明\n';
      rows.forEach(function (r) {
        var cells = [fmtTime(r.ts), DIR_INFO[r.direction] ? DIR_INFO[r.direction][1] : r.direction,
          r.relpath, folderName(r.folder_id), r.size > 0 ? fmtSize(r.size) : '', r.detail || ''];
        csv += cells.map(function (v) {
          var s = String(v == null ? '' : v);
          // Excel 公式注入防护：以 = + - @ 开头的文本前置单引号。
          if (/^[=+\-@\t\r]/.test(s)) s = "'" + s;
          return '"' + s.replace(/"/g, '""') + '"';
        }).join(',') + '\n';
      });
      var blob = new Blob([csv], { type: 'text/csv;charset=utf-8' });
      var a = document.createElement('a');
      a.href = URL.createObjectURL(blob);
      a.download = 'lansync-history.csv';
      document.body.appendChild(a); a.click(); a.remove();
      setTimeout(function () { URL.revokeObjectURL(a.href); }, 1000);
      showToast('已导出 ' + rows.length + ' 条记录', 'ok');
    };
    bindHistMore();
  }

  // SSE 刷新已打开的历史页：只更新统计卡/类型按钮计数/表格区，绝不重建搜索框与下拉框，
  // 否则正在聚焦搜索或中文输入法组词时 DOM 被换节点，组词直接被打断。
  function refreshHistoryDynamic() {
    var all = histState.records || [];
    var count = function (d) {
      return all.filter(function (r) { return d === 'all' || r.direction === d; }).length;
    };
    var sw = document.getElementById('histStatsWrap');
    if (sw) sw.innerHTML = '<div class="grid grid-4">' +
      statCard('记录总数', histState.total, '条', '') +
      statCard('上传', count('up'), '次', '') +
      statCard('下载', count('down'), '次', '') +
      statCard('删除 / 恢复', count('delete') + ' / ' + count('restore'), '', '') +
      '</div>';
    var names = { all: '全部', up: '↑ 上传', down: '↓ 下载', delete: '✕ 删除', restore: '↺ 恢复' };
    $$('[data-hdir]').forEach(function (el) {
      var k = el.dataset.hdir;
      if (names[k] !== undefined) el.textContent = names[k] + ' ' + count(k);
    });
    var folders = state.folders || [];
    var fs = document.getElementById('histFolder');
    var tw = document.getElementById('histTableWrap');
    if (fs && document.activeElement !== fs) {
      var sig = JSON.stringify(folders.map(function (f) { return f.id; }));
      if (fs.dataset.foldersSig !== sig) {
        if (histState.folder && !folders.some(function (f) { return f.id === histState.folder; })) histState.folder = '';
        fs.innerHTML = '<option value="">全部文件夹</option>' +
          folders.map(function (f) { return option(f.id, f.name || f.path, histState.folder); }).join('');
        fs.dataset.foldersSig = sig;
      }
    }
    if (tw) { tw.innerHTML = histTableHtml(); }
    bindHistMore();
  }

  // ---------- 设置 ----------
  function renderSettings() {
    var c = state.config || {}, d = state.device || {};
    var themeVal = c.theme === 'auto' ? 'system' : (c.theme || 'system');
    var html = '<div class="grid grid-2">' +
      '<div class="card"><div class="card-title">设备</div>' +
      '<div class="field"><label>设备名称</label><input class="input" id="setDevName" value="' + esc(c.device_name || '') + '"></div>' +
      '<div class="field"><label>主题</label><select class="select" id="setTheme">' +
        option('system', '跟随系统', themeVal) + option('light', '浅色', themeVal) + option('dark', '深色', themeVal) + '</select></div>' +
      '<div class="field"><label style="display:flex;align-items:center;gap:8px;cursor:pointer"><input type="checkbox" id="setLightweight"' + (c.lightweight_mode !== false ? ' checked' : '') + '> 轻量模式</label>' +
        '<div class="hint">关窗时彻底关闭界面内核、释放约 400MB 内存，同步在后台照常进行；点托盘图标再打开。切换后需重启生效。</div></div>' +
      '</div>' +
      '<div class="card"><div class="card-title">同步</div>' +
      '<div class="field"><label>扫描间隔（秒）</label><input class="input" id="setScan" type="number" min="1" value="' + esc(c.scan_interval || 10) + '"></div>' +
      '<div class="field"><label>并发数</label><input class="input" id="setConc" type="number" min="1" value="' + esc(c.max_concurrency || 4) + '"></div>' +
      '<div class="field"><label>分块大小（KB）</label><input class="input" id="setChunk" type="number" min="64" value="' + Math.round((c.chunk_size || 1048576) / 1024) + '"></div>' +
      '</div></div>' +
      '<div class="card" style="margin-top:16px"><div class="card-title">忽略规则 <span class="card-sub">每行一条，支持 *.tmp、.git/；! 开头为例外</span></div>' +
      '<textarea class="textarea" id="setIgnore">' + esc((c.ignore_patterns || []).join('\n')) + '</textarea></div>' +
      '<div class="form-actions"><button class="btn btn-primary" id="btnSaveSettings">保存设置</button></div>' +
      '<div class="card" style="margin-top:16px"><div class="card-title">工具</div>' +
      '<div class="row"><div class="row-main"><div class="row-title">导出运行日志</div><div class="row-meta">日志已自动脱敏，不含令牌和口令</div></div>' +
      '<button class="btn btn-sm" id="btnExportLog">导出</button></div>' +
      '<div class="row"><div class="row-main"><div class="row-title">桌面快捷方式</div><div class="row-meta">在桌面创建 LanSync 图标</div></div>' +
      '<button class="btn btn-sm" id="btnShortcut">创建</button></div></div>' +
      '<div class="card" style="margin-top:16px"><div class="card-title">关于</div>' +
      '<div class="row-meta">LanSync v' + esc(d.version || '') + ' · 设备 ' + esc(d.device_id || '') + '</div>' +
      '<div class="hint">设备 ID 由本机 Windows 标识派生，同一台电脑重装软件也不变；同步授权按它识别，设备列表里显示前 8 位方便区分同名电脑。旧版随机 ID 升级后保持不变，删配置重装才会换成机器绑定 ID。</div>' +
      '<div class="row-meta">数据目录：' + esc(c.data_dir || '') + '</div>' +
      '<div class="form-actions"><button class="btn btn-danger" id="btnQuit">退出 LanSync</button></div></div>';
    $('#pageBody').innerHTML = html;

    $('#btnSaveSettings').onclick = run(function () {
      // 前端范围校验：与后端 clamp 范围一致，超范围直接提示而不是静默被改。
      var scanV = parseFloat($('#setScan').value);
      var concV = parseInt($('#setConc').value, 10);
      var chunkV = parseInt($('#setChunk').value, 10);
      if (!isFinite(scanV) || scanV < 1 || scanV > 60) { showToast('扫描间隔需在 1–60 秒之间', 'warn'); $('#setScan').focus(); return; }
      if (!isFinite(concV) || concV < 1 || concV > 8) { showToast('并发数需在 1–8 之间', 'warn'); $('#setConc').focus(); return; }
      if (!isFinite(chunkV) || chunkV < 16 || chunkV > 4096) { showToast('分块大小需在 16–4096 KB 之间', 'warn'); $('#setChunk').focus(); return; }
      var body = {
        device_name: $('#setDevName').value.trim(),
        theme: $('#setTheme').value,
        lightweight_mode: $('#setLightweight').checked,
        scan_interval: scanV,
        max_concurrency: concV,
        chunk_size: chunkV * 1024,
        ignore_patterns: $('#setIgnore').value.split('\n').map(function (s) { return s.trim(); }).filter(Boolean)
      };
      return api('/api/settings', body).then(function () {
        var lwBefore = c.lightweight_mode !== false;
        var lwChanged = lwBefore !== body.lightweight_mode;
        showToast(lwChanged ? '设置已保存（轻量模式重启后生效）' : '设置已保存', 'ok');
        localStorage.setItem('lansync.theme', body.theme); applyTheme(body.theme);
        themeTouched = true;
        settingsShown = false; // 保存后重建设置页，显示后端规范化后的值
        loadState();
      });
    });
    $('#btnQuit').onclick = function () {
      confirmDanger('退出 LanSync', '确定退出吗？退出后同步会停止，需要时可重新打开 LanSync。', run(function () {
        return api('/api/quit', {}).then(function () { showToast('正在退出…', 'ok'); document.body.innerHTML = '<div style="padding:60px;text-align:center;color:#888">LanSync 已退出，可关闭此窗口。</div>'; });
      }));
    };
    $('#btnExportLog').onclick = run(function () {
      return api('/api/logs/export', {}).then(function (j) { showToast('日志已导出：' + (j.path || ''), 'ok'); });
    });
    $('#btnShortcut').onclick = run(function () {
      return api('/api/shortcut', {}).then(function () { showToast('快捷方式已创建', 'ok'); });
    });
  }

  // ---------- 更新 ----------
  function updateResultHtml(up) {
    if (!up) return '';
    if (up.available) {
      return '<div class="pill info">发现新版本 v' + esc(up.latest || up.version || '') + '</div>' +
        '<div class="hint" style="margin-top:8px;white-space:pre-wrap">' + esc(up.notes || '') + '</div>';
    }
    if (up.error) {
      return '<div class="pill err">检查失败：' + esc(up.error) + '</div>';
    }
    if (up.configured === false) {
      return '<div class="pill err">检查失败：未配置有效的更新仓库</div>';
    }
    if (up.reachable === false) {
      return '<div class="pill err">检查失败：无法连接更新源，请检查网络后重试</div>';
    }
    if (up.checked_at) {
      return '<div class="pill ok">已是最新版本</div>';
    }
    return '';
  }
  function renderUpdate() {
    var job = state.update_job || {};
    // 失败终态（running=false, ok=false, error 非空）也要显示进度卡片与失败原因，
    // 不能只在 running 时渲染导致失败瞬间消失。
    var jobVisible = !!(job && (job.running || job.ok === true || job.error || job.percent != null));
    var html = '<div class="card"><div class="card-title">检查更新</div>' +
      '<div class="row-meta">当前版本 v' + esc((state.device || {}).version || '') + '</div>' +
      '<div class="form-actions"><button class="btn btn-primary" id="btnCheckUpdate">检查更新</button>' +
      '<button class="btn" id="btnApplyUpdate" hidden>下载并安装</button></div>' +
      '<div id="updateResult" style="margin-top:16px"></div>' +
      '<div id="updateCheckProgress"></div>' +
      '<div id="updateJob" style="margin-top:8px"></div></div>';
    if (jobVisible) {
      html += jobHtml(job);
    }
    $('#pageBody').innerHTML = html;

    // 后台自动检查已发现新版本时，进入页面直接展示结果（不用再点一次检查）。
    if (!updateUi.resultHtml && state.update && (state.update.available || state.update.error || state.update.checked_at)) {
      updateUi.resultHtml = updateResultHtml(state.update);
      updateUi.applyHidden = !state.update.available;
    }

    // 恢复 SSE 刷新前的临时状态（检查结果/检查中/安装按钮），避免被重建冲掉。
    var checkBtn = $('#btnCheckUpdate');
    checkBtn.disabled = updateUi.checking;
    checkBtn.textContent = updateUi.checking ? '检查中…' : '检查更新';
    $('#updateResult').innerHTML = updateUi.resultHtml;
    $('#updateCheckProgress').innerHTML = updateUi.checkTask ? checkProgressHtml(updateUi.checkTask) : '';
    var applyBtn = $('#btnApplyUpdate');
    applyBtn.hidden = updateUi.applyHidden;
    applyBtn.disabled = jobVisible && job.running === true;
    applyBtn.textContent = (jobVisible && job.running) ? '正在安装…' : '下载并安装';

    // 关键：每次重建页面都重新绑定两个按钮的点击事件。
    // 后台 SSE 事件会触发 loadState→render 重建 DOM；如果只在检查更新回调里
    // 绑一次，按钮一重建 onclick 就丢了，用户点「下载并安装」会毫无反应。
    applyBtn.onclick = run(function () {
      var btn = this;
      btn.disabled = true; btn.textContent = '正在启动…';
      return api('/api/update/apply', {}).then(function (jj) {
        // 立刻把后端返回的初始 job 写进 state 并重绘，进度条马上出现在「检查更新」页里，
        // 不用等 SSE 再兜一圈；后续 SSE update_job 事件会持续刷新百分比与明细。
        if (jj.job && state) state.update_job = jj.job;
        showToast('已开始下载更新', 'ok');
        if (page === 'update') renderUpdate();
      }).catch(function (e) {
        btn.disabled = false; btn.textContent = '下载并安装';
        throw e;
      });
    });

    checkBtn.onclick = function () {
      var btn = this;
      updateUi.checking = true;
      updateUi.checkTask = null;
      updateUi.resultHtml = '';
      btn.disabled = true; btn.textContent = '检查中…';
      api('/api/update/check', {}).then(function (j) {
        updateUi.checking = false;
        var up = j.update || {};
        updateUi.resultHtml = updateResultHtml(up);
        updateUi.applyHidden = !up.available;
        if (page === 'update') renderUpdate();
      }).catch(function (e) {
        updateUi.checking = false;
        updateUi.resultHtml = '<div class="pill err">检查失败：' + esc(e.message) + '</div>';
        updateUi.applyHidden = true;
        if (page === 'update') renderUpdate();
      });
    };
  }
  // 检查更新的进度直接内嵌在「检查更新」页里，不再走右下角浮层（浮层关不掉、会挡住界面）。
  function checkProgressHtml(t) {
    var pct = Math.max(0, Math.min(100, Number(t.percent) || 0));
    var stateTxt = t.state === 'failed' ? '失败' : (t.state === 'done' ? '完成' : '进行中');
    var logs = (t.details || []).slice(-6).map(function (d) { return '<div>· ' + esc(d) + '</div>'; }).join('');
    return '<div class="card" style="margin-top:16px"><div class="card-title">检查进度 <span class="card-sub">' + esc(stateTxt) + '</span></div>' +
      '<div class="progress"><i style="width:' + pct + '%"></i></div>' +
      '<div class="hint" style="margin-top:8px">' + esc(t.phase || t.detail || '') + ' · ' + Math.round(pct) + '%' +
      (t.error ? ' · <span style="color:var(--danger)">' + esc(t.error) + '</span>' : '') + '</div>' +
      (logs ? '<div class="task-log" style="margin-top:8px">' + logs + '</div>' : '') + '</div>';
  }
  function jobHtml(job) {
    var pct = Number(job.percent) || 0;
    var phase = job.phase || job.detail || '';
    var details = job.details || [];
    var logs = details.slice(-6).map(function (d) { return '<div>· ' + esc(d) + '</div>'; }).join('');
    var stateTxt = job.ok ? '已完成' : (job.running ? '进行中' : (job.error ? '失败' : ''));
    var bytes = (job.total ? fmtSize(job.downloaded) + ' / ' + fmtSize(job.total) : '');
    return '<div class="card" style="margin-top:16px"><div class="card-title">更新进度 <span class="card-sub">' + esc(stateTxt) + '</span></div>' +
      '<div class="progress"><i style="width:' + Math.max(0, Math.min(100, pct)) + '%"></i></div>' +
      '<div class="hint" style="margin-top:8px">' + esc(phase) + ' · ' + Math.round(pct) + '%' +
      (bytes ? ' · ' + bytes : '') +
      (job.error ? ' · <span style="color:var(--danger)">' + esc(job.error) + '</span>' : '') + '</div>' +
      (logs ? '<div class="task-log" style="margin-top:8px">' + logs + '</div>' : '') + '</div>';
  }

  // ---------- 渲染分发 ----------
  function render() {
    if (!state) return;
    if (page === 'history' && document.getElementById('histSearch') && document.getElementById('histTableWrap')) {
      // 历史页已渲染时 SSE 只走增量刷新，绝不换搜索框 DOM（保护焦点与输入法组词）。
      refreshHistoryDynamic();
      updateBadges();
      return;
    }
    if (page === 'settings' && settingsShown) {
      // 设置页渲染后 SSE 刷新不再重建 DOM，避免清空正在编辑的输入框。
      updateBadges();
      return;
    }
    if (page === 'settings') settingsShown = true;
    ({
      home: renderHome, folders: renderFolders, devices: renderDevices, history: renderHistory,
      trash: renderTrash, conflicts: renderConflicts, settings: renderSettings, update: renderUpdate
    })[page]();
    updateBadges();
  }
  function updateBadges() {
    var cc = state.conflict_total != null ? state.conflict_total : (state.conflicts || []).length;
    var badge = $('#badgeConflicts');
    if (cc > 0) { badge.hidden = false; badge.textContent = cc; } else badge.hidden = true;
    var upd = state.update || {};
    $('#dotUpdate').hidden = !(upd.available);
    var pending = (state.pair_requests || []).length + (state.share_offers || []).length;
    var bd = $('#badgeDevices');
    if (bd) {
      if (pending > 0) { bd.hidden = false; bd.textContent = pending; } else bd.hidden = true;
    }
  }

  // ---------- 顶栏/侧栏刷新 ----------
  function refreshChrome() {
    if (!state) return;
    var d = state.device || {}, st = state.stats || {};
    $('#devName').textContent = d.device_name || '本机';
    $('#versionText').textContent = 'v' + (d.version || '');
    var active = st.active || 0;
    var dot = $('#syncDot');
    dot.className = 'sync-dot' + (active > 0 ? ' busy' : ((state.peers || []).some(function (p) { return p.online; }) ? ' online' : ''));
    $('#syncBarText').textContent = active > 0 ? ('同步中 ' + active + ' 项') : '同步就绪';
    $('#syncSpeed').textContent = active > 0 ? fmtSpeed(st.speed) : '';
  }

  // ---------- 数据加载 ----------
  var stateReqSeq = 0;
  var stateAppliedSeq = 0;
  var shownRestoredUpdateResult = false;
  async function loadState() {
    var reqSeq = ++stateReqSeq;
    try {
      var j = await api('/api/state');
      // 并发请求乱序返回时丢弃过期快照，防止旧状态覆盖刚操作后的新状态。
      if (reqSeq < stateAppliedSeq) return;
      stateAppliedSeq = reqSeq;
      state = j.state;
      // 任务进度：SSE 事件负责实时推送；快照由纯函数 mergeTaskSnapshots 补齐并只对账收敛终态，
      // 不覆盖正在增长的运行中进度（overflow 清队列或断连漏掉终态事件时也能靠快照收尾）。
      if (state.tasks) {
        var checkUpdated = mergeTaskSnapshots(tasks, state.tasks, dismissedTasks, updateUi);
        if (tasks.length > 6) tasks.splice(0, tasks.length - 6);
        renderTaskOverlay();
        if (checkUpdated && page === 'update') renderUpdate();
      }
      // 后端 config.theme 是持久化的主题设置：启动时以它为准（仅当用户本会话
      // 没手动切过主题），修复「后端存深色但界面显示系统浅色」的不一致。
      if (!themeTouched && state.config && state.config.theme) {
        var bt = state.config.theme === 'auto' ? 'system' : state.config.theme;
        if (localStorage.getItem('lansync.theme') !== bt) localStorage.setItem('lansync.theme', bt);
        applyTheme(bt);
      }
      $('#bootMask').classList.add('hidden');
      $('#appRoot').hidden = false;
      if (!shownRestoredUpdateResult && state.update_job && state.update_job.restored_result) {
        shownRestoredUpdateResult = true;
        if (state.update_job.ok === false) {
          showToast('上次自动更新未完成：' + (state.update_job.error || state.update_job.detail || '已恢复旧版本'), 'err');
        }
      }
      refreshChrome();
      if (page === 'history' || page === 'home') await loadHistory(false, true);
      render();
    } catch (e) {
      if ($('#appRoot').hidden) $('#bootMask').innerHTML = '<div class="boot-text">无法连接 LanSync：' + esc(e.message) + '</div>';
    }
  }

  // ---------- SSE 实时事件 ----------
  function connectEvents() {
    if (events) events.close();
    try {
      events = new EventSource('/api/events');
      // 'log' 不触发全页刷新：日志变化频繁，重建整页会打断用户输入/操作。
      ['folders', 'peers', 'stats', 'items', 'items_remove', 'shares', 'share_offer', 'update', 'update_job', 'overflow',
       'pair_request', 'pair_request_sent', 'pair_rejected', 'paired', 'folder_synced'].forEach(function (name) {
        events.addEventListener(name, scheduleRefresh);
      });
      // 每次 SSE 连接建立服务端都会先发 hello：首次连接启动时已拉过状态，
      // 断线自动重连后的 hello 必须触发全量重拉，补齐断连期间漏掉的状态变化。
      var firstHello = true;
      events.addEventListener('hello', function () {
        if (firstHello) { firstHello = false; return; }
        scheduleRefresh();
      });
      // task 事件只更新右下角进度浮层，不重建页面（避免打断正在填写的表单/弹窗）。
      events.addEventListener('task', function (e) {
        try {
          var t = JSON.parse(e.data).task;
          if (t) upsertTask(t);
        } catch (_) {}
      });
      // 配对/共享邀请到达时给出明显提醒（导航也有角标），失败/拒绝也提示原因。
      events.addEventListener('pair_request', function () {
        showToast('收到配对请求：请到「设备与共享」输入对方屏幕上的 6 位配对码', 'info');
      });
      events.addEventListener('pair_request_sent', function (e) {
        try {
          var d = JSON.parse(e.data || '{}');
          if (d.sas) showToast('本机配对码 ' + d.sas + '，请告诉对方输入（也可在「设备与共享」查看）', 'info');
        } catch (_) {}
      });
      events.addEventListener('share_offer', function () {
        showToast('收到共享文件夹邀请，请到「设备与共享」查看', 'info');
      });
      events.addEventListener('pair_rejected', function (e) {
        try {
          var d = JSON.parse(e.data || '{}');
          showToast((d.device_name || '对方') + '：' + (d.message || '未同意配对'), 'warn');
        } catch (_) { showToast('对方未同意配对', 'warn'); }
      });
      events.addEventListener('paired', function (e) {
        try {
          var d = JSON.parse(e.data || '{}');
          if (d.device_name) showToast('已与 ' + d.device_name + ' 配对成功', 'ok');
        } catch (_) {}
      });
      // update_job 进度已在上面的 forEach 里触发 scheduleRefresh、内嵌到「检查更新」页刷新，
      // 不再弹右下角浮层（进度做到页面里了，浮层是重复提示，会挡住界面）。
    } catch (_) {}
  }
  var refreshScheduled = false;
  function scheduleRefresh() {
    if (refreshScheduled) return;
    refreshScheduled = true;
    setTimeout(function () { refreshScheduled = false; loadState(); }, 180);
  }

  // ---------- 顶栏按钮 ----------
  $('#btnTheme').onclick = cycleTheme;
  $('#btnSyncNow').onclick = run(function () {
    var btn = this; btn.disabled = true;
    return api('/api/sync', {}).then(function () { showToast('已触发同步', 'ok'); })
      .finally(function () { btn.disabled = false; });
  });
  $('#syncBar').onclick = function () { gotoPage('home'); };

  // ---------- 启动 ----------
  // 清掉 URL 里的访问令牌 t（首次请求已下发 HttpOnly Cookie），避免长期留在地址栏/历史/Referer。
  try {
    if (/[?&]t=/.test(location.search)) {
      var clean = location.search.replace(/([?&])t=[^&]*&?/, '$1').replace(/[?&]$/, '');
      window.history.replaceState(null, '', location.pathname + (clean || '') + location.hash);
    }
  } catch (_) {}
  // 可选 ?page=xxx：便于自动化直接打开指定页面（正常启动不带此参数，默认总览）。
  var startPage = (location.search.match(/[?&]page=([a-z]+)/) || [])[1];
  if (startPage && pageTitles[startPage]) gotoPage(startPage);
  loadState();
  connectEvents();
})();
