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
  var trashSeq = 0, conflictsSeq = 0; // 异步页面请求序号，避免 SSE 刷新竞态
  var secretHideTimer = null; // 配对码明文显示的自动隐藏定时器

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
    if (sec < 3600) return Math.round(sec / 60) + ' 分钟';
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
        showToast('会话已失效，请重新打开启动器中的地址', 'err');
      }
      throw new Error('unauthorized');
    }
    var j = await r.json().catch(function () { return { ok: false, error: 'HTTP ' + r.status }; });
    if (!j.ok && j.error) throw new Error(j.error);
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
    var dark = t === 'dark' || (t !== 'light' && !window.matchMedia('(prefers-color-scheme: light)').matches);
    document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
  }
  function cycleTheme() {
    var cur = localStorage.getItem('lansync.theme') || 'auto';
    var next = cur === 'auto' ? 'dark' : (cur === 'dark' ? 'light' : 'auto');
    themeTouched = true;
    localStorage.setItem('lansync.theme', next);
    applyTheme(next);
    showToast('主题：' + ({ auto: '跟随系统', dark: '深色', light: '浅色' }[next]), 'ok');
  }

  // ---------- 导航 ----------
  var pageTitles = {
    home: '总览', folders: '共享文件夹', devices: '设备与共享',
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
  function option(v, label, cur) { return '<option value="' + v + '"' + (v === cur ? ' selected' : '') + '>' + label + '</option>'; }

  // ---------- 总览 ----------
  function renderHome() {
    var d = state.device || {}, st = state.stats || {}, peers = state.peers || [], folders = state.folders || [];
    var online = peers.filter(function (p) { return p.online; }).length;
    var counts = st.counts || {};
    var active = st.active || 0;
    var pct = st.percent || 0;
    var html = '<div class="grid grid-4">' +
      statCard('设备', esc(d.device_name || '本机'), 'v' + esc(d.version || ''), '') +
      statCard('在线设备', online, '/ ' + peers.length + ' 台', online > 0 ? 'ok' : '') +
      statCard('共享文件夹', folders.length, '个', '') +
      statCard('冲突 / 失败', (counts.conflict || 0) + ' / ' + (counts.failed || 0), '', (counts.conflict || counts.failed) ? 'err' : 'ok') +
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
    $('#pageBody').innerHTML = html;
  }

  function rowFolder(f, withActions) {
    var peers = (f.matched_peers || []).map(function (p) { return esc(p.name || p.device_id); }).join('、') || '暂无授权设备';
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
      '<div class="row-meta">' + esc(peers) + ' · 最近同步 ' + fmtTime(f.last_sync) + '</div>' + err + '</div>' +
      folderStatusPill(f.status) + '</div>' + actions;
  }

  // ---------- 共享文件夹 ----------
  function renderFolders() {
    var folders = state.folders || [];
    var peers = state.peers || [];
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
      return row + (peers.length ? '<div class="row-meta" style="padding:0 4px 10px">授权设备：' + checks + '</div>' : '');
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
      return api('/api/folders/' + encodeURIComponent(fid), { peers: desired }, 'PATCH').then(function () {
        showToast('授权已更新', 'ok');
        // 延迟刷新，避免立即重建 DOM 打断连续勾选。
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
      var html = '<div class="row-meta" style="margin-bottom:8px">当前：' + esc(l.path || '此电脑') + '</div>' +
        '<div class="row-meta" style="margin-bottom:8px"><button class="btn btn-sm" data-browse="${parent}">↑ 上级</button></div>' +
        '<div class="list">';
      (l.drives || []).forEach(function (d) { html += '<div class="row"><div class="row-main"><button class="btn btn-sm" data-browse="' + esc(d.path || d) + '">' + esc(d.name || d) + '</button></div></div>'; });
      (l.dirs || []).forEach(function (dd) { html += '<div class="row"><div class="row-main"><button class="btn btn-sm" data-browse="' + esc(dd.path) + '">' + esc(dd.name) + '</button></div></div>'; });
      html += '</div>';
      html = html.replace('${parent}', esc(l.parent || ''));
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
  function renderDevices() {
    var peers = state.peers || [], offers = state.share_offers || [], cfg = state.config || {};
    var incoming = state.pair_requests || [], sent = state.sent_pair_requests || [];
    var html = '';

    // 别人发来的配对请求排在最前：必须亲眼核对设备名后手动点「确定」才生效。
    if (incoming.length) {
      html += '<div class="card"><div class="card-title">配对请求 <span class="card-sub">核对设备名后点确定，配对码全程加密传输</span></div><div class="list">' +
        incoming.map(function (r) {
          return '<div class="row"><div class="row-main"><div class="row-title">' + esc(r.device_name) + ' 请求配对</div>' +
            '<div class="row-meta">' + esc(r.address) + ' · ' + fmtTime(r.created_at) + '</div></div>' +
            '<button class="btn btn-sm btn-primary" data-accept-pair="' + esc(r.request_id) + '">确定</button>' +
            '<button class="btn btn-sm" data-reject-pair="' + esc(r.request_id) + '">忽略</button></div>';
        }).join('') + '</div></div>';
    }

    html += '<div class="card"' + (incoming.length ? ' style="margin-top:16px"' : '') + '><div class="card-title">已发现设备 <span class="card-sub">同一局域网内的 LanSync 会自动出现</span></div>';
    var manual = cfg.manual_peers || [];
    if (!peers.length && !manual.length) html += empty('还没有发现设备', '请确认两台电脑在同一个局域网；若路由器隔离了设备，可用下方「手动添加对端」');
    else {
      html += '<div class="list">';
      peers.forEach(function (p) {
        var err = p.last_error ? '<div class="row-meta" style="color:var(--danger)">' + esc(p.last_error) + '</div>' : '';
        // 后端 address 可能已含端口（如 127.0.0.1:18788），不要重复拼 port。
        var base = p.address || '';
        var addr = base.indexOf(':') >= 0 ? base : (base + ':' + (p.port || ''));
        // 手动对端的 entry 必须是 manual_peers 里的原始字符串（后端按它定位删除）。
        var manualEntry = null;
        manual.forEach(function (m) { if (!manualEntry && (m === base || m === addr || base.indexOf(m) >= 0)) manualEntry = m; });
        var waiting = sent.some(function (s) { return s.device_id === p.device_id; });
        var action = '';
        if (p.device_id && !p.paired) {
          action = waiting
            ? '<span class="pill warn">等待对方确定</span>'
            : '<button class="btn btn-sm btn-primary" data-pair="' + esc(p.device_id) + '">配对</button>';
        } else if (p.paired) {
          action = '<span class="pill ok"><span class="dot"></span>' + (p.online ? '在线' : '已配对') + '</span>';
        } else {
          action = '<span class="pill off"><span class="dot"></span>离线</span>';
        }
        html += '<div class="row"><div class="row-main"><div class="row-title">' + esc(p.name || p.device_id) + '</div>' +
          '<div class="row-meta">' + esc(addr) + ' · ' + fmtTime(p.last_seen) + '</div>' + err + '</div>' +
          action +
          (manualEntry !== null ? '<button class="btn btn-sm btn-danger" data-delpeer="' + esc(manualEntry) + '">移除</button>' : '') + '</div>';
      });
      // 手动添加但还没握手的对端也列出来，允许移除
      manual.forEach(function (m) {
        if (peers.some(function (p) {
          var b = p.address || '';
          var a = b.indexOf(':') >= 0 ? b : (b + ':' + (p.port || ''));
          return b === m || a === m || b.indexOf(m) >= 0;
        })) return;
        html += '<div class="row"><div class="row-main"><div class="row-title">' + esc(m) + '</div>' +
          '<div class="row-meta">手动添加 · 等待握手</div></div>' +
          '<span class="pill warn">待连接</span>' +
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

    html += '<div class="card" style="margin-top:16px"><div class="card-title">本机配对码 <span class="card-sub">仅手动添加对端或兼容旧版时使用；自动发现点「配对」无需填码</span></div>' +
      '<div class="row"><div class="row-main"><input class="input" id="secretBox" type="password" value="' + esc(cfg.cluster_secret || '') + '" readonly></div>' +
      '<button class="btn btn-sm" id="btnShowSecret">显示</button><button class="btn btn-sm" id="btnCopySecret">复制</button></div></div>';
    $('#pageBody').innerHTML = html;

    $('#btnShowSecret').onclick = function () {
      var b = $('#secretBox');
      b.type = b.type === 'password' ? 'text' : 'password';
      this.textContent = b.type === 'password' ? '显示' : '隐藏';
      // 明文显示 8 秒后自动隐藏，避免旁边的人看到配对码。
      if (b.type === 'text') {
        clearTimeout(secretHideTimer);
        secretHideTimer = setTimeout(function () {
          var box = $('#secretBox');
          if (box) { box.type = 'password'; }
          var sb = $('#btnShowSecret');
          if (sb) sb.textContent = '显示';
        }, 8000);
      }
    };
    $('#btnCopySecret').onclick = function () {
      var b = $('#secretBox');
      var text = b.value;
      var done = function () { showToast('配对码已复制', 'ok'); };
      var fail = function () { showToast('复制失败，请手动选择', 'warn'); };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done).catch(fail);
      } else {
        b.type = 'text'; b.select();
        try { document.execCommand('copy') ? done() : fail(); } catch (_) { fail(); }
      }
    };
    $$('[data-pair]').forEach(function (b) { b.onclick = run(function () {
      return api('/api/pair/request', { device_id: b.dataset.pair }).then(function () {
        showToast('已发送配对请求，请对方在「设备与共享」点确定', 'ok'); loadState();
      });
    }); });
    $$('[data-accept-pair]').forEach(function (b) { b.onclick = run(function () {
      return api('/api/pair/accept', { request_id: b.dataset.acceptPair }).then(function () {
        showToast('配对成功，可在「共享文件夹」勾选设备授权同步', 'ok'); loadState();
      });
    }); });
    $$('[data-reject-pair]').forEach(function (b) { b.onclick = run(function () {
      return api('/api/pair/reject', { request_id: b.dataset.rejectPair }).then(function () {
        showToast('已忽略配对请求', 'ok'); loadState();
      });
    }); });
    $('#btnAddPeer').onclick = function () {
      modal('手动添加对端',
        '<div class="field"><label>对端地址</label><input class="input" id="peerAddr" placeholder="127.0.0.1:18788 或 http://IP:端口"></div>' +
        '<div class="hint">填写对方设备的同步地址；添加后需双方配对码一致才会连接。</div>',
        '<button class="btn" data-act="cancel">取消</button><button class="btn btn-primary" data-act="add">添加</button>');
      $('#modalBox [data-act="cancel"]').onclick = closeModal;
      $('#modalBox [data-act="add"]').onclick = run(function () {
        var a = $('#peerAddr').value.trim();
        if (!a) { showToast('请输入地址', 'warn'); return; }
        return api('/api/peers', { address: a }).then(function () { closeModal(); showToast('已添加对端', 'ok'); loadState(); });
      });
    };
    $$('[data-delpeer]').forEach(function (b) { b.onclick = run(function () {
      return api('/api/peers?entry=' + encodeURIComponent(b.dataset.delpeer), undefined, 'DELETE')
        .then(function () { showToast('已移除对端', 'ok'); loadState(); });
    }); });
    $$('[data-accept]').forEach(function (b) { b.onclick = run(function () {
      var parts = b.dataset.accept.split('|');
      return api('/api/shares/accept', { folder_id: decodeURIComponent(parts[0]), peer_id: decodeURIComponent(parts[1]) }).then(function () { showToast('已接受邀请', 'ok'); loadState(); });
    }); });
    $$('[data-reject]').forEach(function (b) { b.onclick = run(function () {
      var parts = b.dataset.reject.split('|');
      return api('/api/shares/reject', { folder_id: decodeURIComponent(parts[0]), peer_id: decodeURIComponent(parts[1]) }).then(function () { showToast('已拒绝邀请', 'ok'); loadState(); });
    }); });
  }

  // ---------- 回收区 ----------
  function renderTrash() {
    $('#pageBody').innerHTML = '<div class="card"><div class="card-title">回收区 <span class="card-sub">被删除的文件可在这里恢复，保留一段时间</span></div>' +
      '<div id="trashList">' + empty('正在加载回收区…') + '</div>' +
      '<div class="form-actions"><button class="btn btn-danger" id="btnClearTrash">清空回收区</button></div></div>';
    var seq = ++trashSeq;
    api('/api/trash').then(function (j) {
      if (seq !== trashSeq) return; // 忽略过期响应，避免 SSE 刷新竞态覆盖新 DOM
      var rows = j.entries || [];
      if (!rows.length) { $('#trashList').innerHTML = empty('回收区是空的', '被删除的文件会在这里保留一段时间，可恢复'); return; }
      $('#trashList').innerHTML = '<div class="list">' + rows.map(function (t) {
        var key = encodeURIComponent(t.folder_id) + '|' + encodeURIComponent(String(t.stamp)) + '|' + encodeURIComponent(t.relpath);
        return '<div class="row"><div class="row-main"><div class="row-title">' + esc(t.relpath) + '</div>' +
          '<div class="row-meta">' + esc(t.folder_name || '') + ' · ' + fmtSize(t.size) + ' · 删除于 ' + fmtTime(t.deleted_at) + '</div></div>' +
          '<button class="btn btn-sm btn-primary" data-restore="' + key + '">恢复</button>' +
          '<button class="btn btn-sm btn-danger" data-deltrash="' + key + '">删除</button></div>';
      }).join('') + '</div>';
      $$('[data-restore]').forEach(function (b) { b.onclick = run(function () {
        var p = b.dataset.restore.split('|');
        return api('/api/trash/restore', { folder_id: decodeURIComponent(p[0]), stamp: decodeURIComponent(p[1]), relpath: decodeURIComponent(p[2]) })
          .then(function () { showToast('已恢复', 'ok'); renderTrash(); });
      }); });
      $$('[data-deltrash]').forEach(function (b) { b.onclick = function () {
        confirmDanger('永久删除', '确定永久删除这条回收区记录吗？此操作不可撤销。', run(function () {
          var p = b.dataset.deltrash.split('|');
          return api('/api/trash/delete', { folder_id: decodeURIComponent(p[0]), stamp: decodeURIComponent(p[1]), relpath: decodeURIComponent(p[2]) })
            .then(function () { showToast('已删除', 'ok'); renderTrash(); });
        }));
      }; });
    }).catch(function (e) { $('#trashList').innerHTML = empty('加载失败：' + e.message); });
    $('#btnClearTrash').onclick = function () {
      confirmDanger('清空回收区', '确定清空整个回收区吗？所有文件将无法恢复，此操作不可撤销。', run(function () {
        return api('/api/trash/clear', {}).then(function (j) { showToast('已清空 ' + (j.removed || 0) + ' 条', 'ok'); renderTrash(); });
      }));
    };
  }

  // ---------- 冲突副本 ----------
  function renderConflicts() {
    var seq = ++conflictsSeq;
    api('/api/conflicts').then(function (j) {
      if (seq !== conflictsSeq) return; // 忽略过期响应
      var conflicts = j.conflicts || [];
      var html = '<div class="card"><div class="card-title">冲突副本 <span class="card-sub">双方同时修改同一文件时保留的副本，内容不会丢</span></div>';
      if (!conflicts.length) html += empty('没有冲突副本', '两端同时改同一文件时才会产生');
      else {
        html += '<div class="list">' + conflicts.map(function (c) {
          return '<div class="row"><div class="row-main"><div class="row-title">' + esc(c.relpath || c.path || c.name) + '</div>' +
            '<div class="row-meta">' + esc(c.folder_name || '') + ' · ' + fmtSize(c.size) + ' · id ' + esc(c.id) + '</div></div>' +
            '<button class="btn btn-sm" data-resolve="' + esc(c.id) + '">标记已处理</button></div>';
        }).join('') + '</div>';
      }
      html += '</div>';
      $('#pageBody').innerHTML = html;
      $$('[data-resolve]').forEach(function (b) { b.onclick = run(function () {
        return api('/api/conflicts/resolve', { id: parseInt(b.dataset.resolve, 10) }).then(function () { showToast('已标记处理', 'ok'); renderConflicts(); });
      }); });
    }).catch(function (e) { $('#pageBody').innerHTML = empty('加载失败：' + e.message); });
  }

  // ---------- 设置 ----------
  function renderSettings() {
    var c = state.config || {}, d = state.device || {};
    var html = '<div class="grid grid-2">' +
      '<div class="card"><div class="card-title">设备</div>' +
      '<div class="field"><label>设备名称</label><input class="input" id="setDevName" value="' + esc(c.device_name || '') + '"></div>' +
      '<div class="field"><label>配对码（手动添加对端或旧版兼容用；自动发现点「配对」无需填写）</label><div style="display:flex;gap:8px"><input class="input" id="setSecret" type="password" value="' + esc(c.cluster_secret || '') + '"><button class="btn btn-sm" id="btnGenSecret" style="flex:none">生成</button><button class="btn btn-sm" id="btnShowSetSecret" style="flex:none">显示</button></div></div>' +
      '<div class="field"><label>主题</label><select class="select" id="setTheme">' +
        option('auto', '跟随系统', c.theme) + option('light', '浅色', c.theme) + option('dark', '深色', c.theme) + '</select></div>' +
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
      '<div class="row"><div class="row-main"><div class="row-title">导出运行日志</div><div class="row-meta">日志已自动脱敏，不含令牌和配对码</div></div>' +
      '<button class="btn btn-sm" id="btnExportLog">导出</button></div>' +
      '<div class="row"><div class="row-main"><div class="row-title">导入旧配置</div><div class="row-meta">从旧版 config.json 导入设备/配对码/文件夹，不覆盖本机身份</div></div>' +
      '<button class="btn btn-sm" id="btnImportCfg">导入</button></div>' +
      '<div class="row"><div class="row-main"><div class="row-title">桌面快捷方式</div><div class="row-meta">在桌面创建 LanSync 图标</div></div>' +
      '<button class="btn btn-sm" id="btnShortcut">创建</button></div></div>' +
      '<div class="card" style="margin-top:16px"><div class="card-title">关于</div>' +
      '<div class="row-meta">LanSync v' + esc(d.version || '') + ' · 设备 ' + esc(d.device_id || '') + '</div>' +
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
        cluster_secret: $('#setSecret').value.trim(),
        theme: $('#setTheme').value,
        lightweight_mode: $('#setLightweight').checked,
        scan_interval: scanV,
        max_concurrency: concV,
        chunk_size: chunkV * 1024,
        ignore_patterns: $('#setIgnore').value.split('\n').map(function (s) { return s.trim(); }).filter(Boolean)
      };
      return api('/api/settings', body).then(function () {
        showToast('设置已保存', 'ok');
        localStorage.setItem('lansync.theme', body.theme); applyTheme(body.theme);
        loadState();
      });
    });
    $('#btnGenSecret').onclick = function () {
      // 纯前端生成随机配对码（本地生成，保存才写后端）
      var chars = 'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789';
      var arr = new Uint32Array(12);
      if (window.crypto && crypto.getRandomValues) crypto.getRandomValues(arr);
      else for (var i = 0; i < arr.length; i++) arr[i] = Math.floor(Math.random() * 4294967296);
      var s = '';
      for (var j = 0; j < arr.length; j++) s += chars[arr[j] % chars.length];
      $('#setSecret').value = s;
      $('#setSecret').type = 'text';
      // 生成的配对码明文显示 8 秒后自动隐藏。
      clearTimeout(secretHideTimer);
      secretHideTimer = setTimeout(function () {
        var box = $('#setSecret');
        if (box) box.type = 'password';
      }, 8000);
      showToast('已生成新配对码，记得点「保存设置」', 'ok');
    };
    $('#btnShowSetSecret').onclick = function () { var b = $('#setSecret'); b.type = b.type === 'password' ? 'text' : 'password'; };
    $('#btnQuit').onclick = function () {
      confirmDanger('退出 LanSync', '确定退出吗？退出后同步会停止，托盘驻留时可在托盘重新打开。', run(function () {
        return api('/api/quit', {}).then(function () { showToast('正在退出…', 'ok'); document.body.innerHTML = '<div style="padding:60px;text-align:center;color:#888">LanSync 已退出，可关闭此窗口。</div>'; });
      }));
    };
    $('#btnExportLog').onclick = run(function () {
      return api('/api/logs/export', {}).then(function (j) { showToast('日志已导出：' + (j.path || ''), 'ok'); });
    });
    $('#btnImportCfg').onclick = function () {
      modal('导入旧配置',
        '<div class="field"><label>config.json 路径</label><input class="input" id="impPath" placeholder="D:\\旧配置\\config.json"></div>' +
        '<div class="hint">导入设备名、配对码、共享文件夹等；本机设备身份与更新源保持不变。</div>',
        '<button class="btn" data-act="cancel">取消</button><button class="btn btn-primary" data-act="import">导入</button>');
      $('#modalBox [data-act="cancel"]').onclick = closeModal;
      $('#modalBox [data-act="import"]').onclick = run(function () {
        var p = $('#impPath').value.trim();
        if (!p) { showToast('请输入路径', 'warn'); return; }
        return api('/api/config/import', { path: p }).then(function () { closeModal(); showToast('配置已导入', 'ok'); loadState(); });
      });
    };
    $('#btnShortcut').onclick = run(function () {
      return api('/api/shortcut', {}).then(function () { showToast('快捷方式已创建', 'ok'); });
    });
  }

  // ---------- 更新 ----------
  function renderUpdate() {
    var u = state.update || {}, job = state.update_job || {};
    var jobRunning = !!(job.running || (job.percent != null && job.percent < 100 && !job.ok));
    var html = '<div class="card"><div class="card-title">检查更新</div>' +
      '<div class="row-meta">当前版本 v' + esc((state.device || {}).version || '') + '</div>' +
      '<div class="form-actions"><button class="btn btn-primary" id="btnCheckUpdate">检查更新</button>' +
      '<button class="btn" id="btnApplyUpdate" hidden>下载并安装</button></div>' +
      '<div id="updateResult" style="margin-top:16px"></div>' +
      '<div id="updateCheckProgress"></div>' +
      '<div id="updateJob" style="margin-top:8px"></div></div>';

    // 后端 update_job 字段是 running/phase/detail/details/percent/ok/error，
    // 早期版本误读 state/step 导致条件恒假、进度条从未显示。按真实字段判断与渲染。
    if (jobRunning) {
      html += jobHtml(job);
    }
    $('#pageBody').innerHTML = html;

    // 恢复 SSE 刷新前的临时状态（检查结果/检查中/安装按钮），避免被重建冲掉。
    var checkBtn = $('#btnCheckUpdate');
    checkBtn.disabled = updateUi.checking;
    checkBtn.textContent = updateUi.checking ? '检查中…' : '检查更新';
    $('#updateResult').innerHTML = updateUi.resultHtml;
    $('#updateCheckProgress').innerHTML = updateUi.checkTask ? checkProgressHtml(updateUi.checkTask) : '';
    var applyBtn = $('#btnApplyUpdate');
    applyBtn.hidden = updateUi.applyHidden;
    applyBtn.disabled = jobRunning;
    applyBtn.textContent = jobRunning ? '正在安装…' : '下载并安装';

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
        renderUpdate();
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
        if (up.available) {
          updateUi.resultHtml = '<div class="pill info">发现新版本 v' + esc(up.version || '') + '</div>' +
            '<div class="hint" style="margin-top:8px">' + esc(up.notes || '') + '</div>';
          updateUi.applyHidden = false;
        } else {
          updateUi.resultHtml = '<div class="pill ok">已是最新版本</div>';
          updateUi.applyHidden = true;
        }
        renderUpdate();
      }).catch(function (e) {
        updateUi.checking = false;
        updateUi.resultHtml = '<div class="pill err">检查失败：' + esc(e.message) + '</div>';
        renderUpdate();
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
    ({
      home: renderHome, folders: renderFolders, devices: renderDevices,
      trash: renderTrash, conflicts: renderConflicts, settings: renderSettings, update: renderUpdate
    })[page]();
    var cc = (state.conflicts || []).length;
    var badge = $('#badgeConflicts');
    if (cc > 0) { badge.hidden = false; badge.textContent = cc; } else badge.hidden = true;
    var upd = state.update || {};
    $('#dotUpdate').hidden = !(upd.available);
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
  async function loadState() {
    try {
      var j = await api('/api/state');
      state = j.state;
      // 任务进度：SSE 事件负责实时推送；快照只补齐本地没有的任务，
      // 不用滞后的快照覆盖本地已收到的新进度（否则进度条会往回跳）。
      if (state.tasks) {
        state.tasks.forEach(function (st) {
          // 检查更新的进度内嵌在「检查更新」页里，不进右下角浮层。
          if (st.name === '检查更新') return;
          if (!dismissedTasks[st.id] && !tasks.some(function (t) { return t.id === st.id; })) tasks.push(st);
        });
        if (tasks.length > 6) tasks.splice(0, tasks.length - 6);
        renderTaskOverlay();
      }
      // 后端 config.theme 是持久化的主题设置：启动时以它为准（仅当用户本会话
      // 没手动切过主题），修复「后端存深色但界面显示系统浅色」的不一致。
      if (!themeTouched && state.config && state.config.theme) {
        var bt = state.config.theme;
        if (localStorage.getItem('lansync.theme') !== bt) localStorage.setItem('lansync.theme', bt);
        applyTheme(bt);
      }
      $('#bootMask').classList.add('hidden');
      $('#appRoot').hidden = false;
      refreshChrome();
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
       'pair_request', 'pair_request_sent', 'pair_rejected', 'paired'].forEach(function (name) {
        events.addEventListener(name, scheduleRefresh);
      });
      // task 事件只更新右下角进度浮层，不重建页面（避免打断正在填写的表单/弹窗）。
      events.addEventListener('task', function (e) {
        try {
          var t = JSON.parse(e.data).task;
          if (t) upsertTask(t);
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
      history.replaceState(null, '', location.pathname + (clean || '') + location.hash);
    }
  } catch (_) {}
  // 可选 ?page=xxx：便于自动化直接打开指定页面（正常启动不带此参数，默认总览）。
  var startPage = (location.search.match(/[?&]page=([a-z]+)/) || [])[1];
  if (startPage && pageTitles[startPage]) gotoPage(startPage);
  loadState();
  connectEvents();
})();
