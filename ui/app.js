// EdgeKVM 控制界面主逻辑：口令引导、SSE 实时同步、设备与配对、开关路由与画布联动。

import {
  ControlApi,
  bootstrapToken,
  clearStoredToken,
  deviceIdHex,
  shortDeviceId,
  storeToken,
} from './api.js';
import { WorkspaceCanvas } from './canvas.js';

const FIREWALL_DEFAULT = '本机防火墙可能阻止发现，请放行专用网络上的 EdgeKVM 端口';

const SWITCH_LABELS = {
  allow_discovery_and_pairing: '允许新设备发现与配对',
  pause_local_sharing: '暂停本机共享',
  allow_incoming_control: '允许接收键鼠控制',
  allow_clipboard_sync: '允许同步文本剪贴板',
  allow_peer_introduced_join: '允许群内其他设备引入新设备',
};

const dom = {};
let api = null;
let snapshot = null;
let model = { devices: [], sharedEdges: [], routing: {} };
let pendingPairings = [];
const answeredPairings = new Set();
let activePairingSessionId = null;
let scanResult = null;
let firewallDismissed = false;
let conflictNotice = null;
let dismissedConflictKey = '';
let sseSource = null;
let sseOpen = false;
let sseRetryMs = 1000;
let reconnectTimer = null;
let pollTimer = null;
let refreshDebounce = null;
let refreshInFlight = false;
let refreshQueued = false;
let hasSnapshot = false;
let canvas = null;

function cacheDom() {
  const ids = [
    'sseChip',
    'sseDot',
    'sseText',
    'onlineChip',
    'edgeChip',
    'focusChip',
    'pointerChip',
    'lockChip',
    'pauseChip',
    'tokenGate',
    'tokenForm',
    'tokenInput',
    'tokenError',
    'firewallBanner',
    'firewallText',
    'firewallGuidance',
    'firewallDismiss',
    'conflictBanner',
    'conflictText',
    'conflictDismiss',
    'approvalBanner',
    'approvalList',
    'globalNotice',
    'globalNoticeText',
    'globalNoticeDismiss',
    'modeClick',
    'modeFollow',
    'toggleFocusLock',
    'toggleEdgeBuffer',
    'toggleShortcutMove',
    'stageCanvas',
    'actionStatus',
    'layoutMeta',
    'deviceList',
    'leaveGroup',
    'scanButton',
    'scanHint',
    'scanList',
    'manualPairForm',
    'manualTarget',
    'pairingHint',
    'swAllowDiscovery',
    'swPauseSharing',
    'swAllowIncoming',
    'swAllowClipboard',
    'swAllowIntroduced',
    'routingList',
    'pairingModal',
    'pairingPeer',
    'pairingRole',
    'pairingCode',
    'pairingQueueHint',
    'pairingReject',
    'pairingAccept',
  ];
  for (const id of ids) dom[id] = document.getElementById(id);
}

function createEl(tag, className, text) {
  const element = document.createElement(tag);
  if (className) element.className = className;
  if (text !== undefined) element.textContent = text;
  return element;
}

function setStatus(text) {
  if (dom.actionStatus) dom.actionStatus.textContent = text;
}

function showGlobalNotice(message) {
  dom.globalNoticeText.textContent = message;
  dom.globalNotice.classList.remove('hidden');
}

function hideGlobalNotice() {
  dom.globalNotice.classList.add('hidden');
}

function setSseStatus(connected, text) {
  dom.sseDot.className = `dot ${connected ? 'dot-green' : 'dot-amber'}`;
  dom.sseText.textContent = text || (connected ? '实时同步正常' : '未连接');
}

function formatPairingCode(value) {
  const digits = String(value || '').replace(/\D/g, '').slice(0, 6);
  if (digits.length === 6) return `${digits.slice(0, 3)} ${digits.slice(3)}`;
  return String(value || '------');
}

function osLabel(kind) {
  if (kind === 'Linux') return 'Linux';
  if (kind === 'Windows') return 'Windows';
  return '其他系统';
}

function buildModel(snap) {
  const ws = snap.workspace || {};
  const placements = new Map();
  for (const placement of ws.placements || []) {
    placements.set(deviceIdHex(placement.device_id), placement);
  }
  const peers = new Map();
  for (const peer of snap.peers || []) {
    peers.set(deviceIdHex(peer.device_id_hex || peer.device_id), peer);
  }
  const localHex = deviceIdHex(snap.device_id_hex || snap.device_id);
  const devices = [];
  for (const group of ws.groups || []) {
    const key = deviceIdHex(group.device_id);
    const placement = placements.get(key) || { x: 0, y: 0 };
    const peer = peers.get(key);
    const isLocal = key === localHex;
    const online = isLocal ? true : Boolean(peer ? peer.online : group.online);
    const displayName = isLocal
      ? snap.display_name || '本机设备'
      : (peer && peer.display_name) || `设备 ${shortDeviceId(key)}`;
    const screens = (group.screens || []).map((screen) => ({
      id: String(screen.id),
      x: screen.x,
      y: screen.y,
      w: screen.w,
      h: screen.h,
      scaleMilli: screen.scale_milli || 1000,
      kind: screen.kind,
      primary: String(group.primary) === String(screen.id),
    }));
    devices.push({ key, isLocal, displayName, online, x: placement.x, y: placement.y, screens });
  }
  const sharedEdges = (ws.shared_edges || []).map((edge) => ({
    id: edge.id,
    vertical: Boolean(edge.vertical),
    pos: edge.pos,
    x1: edge.x1,
    y1: edge.y1,
    x2: edge.x2,
    y2: edge.y2,
    length: edge.length,
    aDevice: deviceIdHex(edge.a_device),
    aScreen: String(edge.a_screen),
    aSide: edge.a_side,
    bDevice: deviceIdHex(edge.b_device),
    bScreen: String(edge.b_screen),
    bSide: edge.b_side,
  }));
  const routing = snap.routing || {};
  return {
    devices,
    sharedEdges,
    routing: {
      pointerDevice: deviceIdHex(routing.pointer_device),
      pointerScreen: String(routing.pointer_screen || ''),
      pointerXy: Array.isArray(routing.pointer_xy) ? routing.pointer_xy : [0, 0],
      focusedDevice: deviceIdHex(routing.focused_device),
      focusedScreen: String(routing.focused_screen || ''),
      focusMode: routing.focus_mode === 'Follow' ? 'Follow' : 'Click',
      focusLocked: Boolean(routing.focus_locked),
      edgeBuffer: Boolean(routing.edge_buffer),
      edgeBufferThreshold: routing.edge_buffer_threshold ?? 14,
      shortcutMoveCursor: Boolean(routing.shortcut_move_cursor),
    },
  };
}

function screenRef(snap, deviceIdValue, screenIdValue) {
  const key = deviceIdHex(deviceIdValue);
  const device = model.devices.find((item) => item.key === key);
  const name = device ? device.displayName : `设备 ${shortDeviceId(key)}`;
  return `${name} · ${screenIdValue || '--'}`;
}

function applySnapshot(snap) {
  if (!snap || typeof snap !== 'object') return;
  snapshot = snap;
  syncPendingFromSnapshot(snap);
  if (snap.recent_layout_conflict) conflictNotice = snap.recent_layout_conflict;
  model = buildModel(snap);
  renderAll();
  renderPairingModal();
  if (!hasSnapshot) {
    hasSnapshot = true;
    setStatus('已连接后台引擎，实时同步中。');
  }
}

function syncPendingFromSnapshot(snap) {
  const incoming = Array.isArray(snap.pending_pairings) ? snap.pending_pairings : [];
  const reported = new Set();
  const next = [];
  for (const item of incoming) {
    reported.add(item.session_id);
    if (!answeredPairings.has(item.session_id)) next.push(item);
  }
  for (const id of Array.from(answeredPairings)) {
    if (!reported.has(id)) answeredPairings.delete(id);
  }
  pendingPairings = next;
}

function renderAll() {
  if (!snapshot) return;
  renderStatusChips(snapshot);
  renderRoutingControls(snapshot);
  renderSwitches(snapshot);
  renderDeviceList(snapshot);
  renderRoutingList(snapshot);
  renderApprovalBanner(snapshot);
  renderConflictBanner();
  dom.layoutMeta.textContent = `全局排布版本 ${snapshot.workspace?.rev ?? '--'}`;
  if (canvas) canvas.setModel(model);
}

function renderStatusChips(snap) {
  const devices = model.devices;
  let onlineCount = 0;
  for (const device of devices) {
    if (device.online) onlineCount += 1;
  }
  dom.onlineChip.textContent = `${onlineCount} 台设备在线`;
  dom.edgeChip.textContent = `${model.sharedEdges.length} 条共享边`;
  const routing = snap.routing || {};
  dom.focusChip.textContent = `焦点屏幕：${screenRef(snap, routing.focused_device, routing.focused_screen)}`;
  dom.pointerChip.textContent = `鼠标所在屏：${screenRef(snap, routing.pointer_device, routing.pointer_screen)}`;
  dom.lockChip.classList.toggle('hidden', !routing.focus_locked);
  dom.pauseChip.classList.toggle('hidden', !(snap.switches && snap.switches.pause_local_sharing));
}

function renderRoutingControls(snap) {
  const routing = snap.routing || {};
  const mode = routing.focus_mode === 'Follow' ? 'Follow' : 'Click';
  dom.modeClick.setAttribute('aria-pressed', String(mode === 'Click'));
  dom.modeFollow.setAttribute('aria-pressed', String(mode === 'Follow'));
  const locked = Boolean(routing.focus_locked);
  dom.toggleFocusLock.setAttribute('aria-pressed', String(locked));
  dom.toggleFocusLock.textContent = `焦点锁定：${locked ? '开' : '关'}`;
  const buffered = Boolean(routing.edge_buffer);
  dom.toggleEdgeBuffer.setAttribute('aria-pressed', String(buffered));
  dom.toggleEdgeBuffer.textContent = buffered
    ? `边缘缓冲：开（推入 ${routing.edge_buffer_threshold ?? 14} px）`
    : '边缘缓冲：关';
  const moveCursor = Boolean(routing.shortcut_move_cursor);
  dom.toggleShortcutMove.setAttribute('aria-pressed', String(moveCursor));
  dom.toggleShortcutMove.textContent = `快捷键切焦移动鼠标：${moveCursor ? '开' : '关'}`;
}

function renderSwitches(snap) {
  const switches = snap.switches || {};
  dom.swAllowDiscovery.checked = Boolean(switches.allow_discovery_and_pairing);
  dom.swPauseSharing.checked = Boolean(switches.pause_local_sharing);
  dom.swAllowIncoming.checked = Boolean(switches.allow_incoming_control);
  dom.swAllowClipboard.checked = Boolean(switches.allow_clipboard_sync);
  dom.swAllowIntroduced.checked = Boolean(switches.allow_peer_introduced_join);
}

function buildDeviceRow(options) {
  const row = createEl('li', 'device-item');
  const main = createEl('div', 'device-main');
  const dot = createEl('span', `dot ${options.online && !options.revoked ? 'dot-green' : 'dot-red'}`);
  dot.setAttribute('aria-hidden', 'true');
  const textWrap = createEl('div');
  textWrap.append(createEl('span', 'device-name', options.name));
  for (const line of options.metaLines) {
    textWrap.append(createEl('span', 'device-meta', line));
  }
  main.append(dot, textWrap);
  const actions = createEl('div', 'device-actions');
  const focusButton = createEl('button', 'btn btn-small', options.focused ? '焦点屏幕' : '切为焦点');
  focusButton.type = 'button';
  focusButton.disabled = options.focused || !options.online || Boolean(options.revoked);
  focusButton.addEventListener('click', () => switchFocusTo(options.deviceHex));
  actions.append(focusButton);
  if (options.canRemove) {
    const removeButton = createEl('button', 'btn btn-small btn-danger', '移除');
    removeButton.type = 'button';
    removeButton.addEventListener('click', () => removePeer(options.deviceHex, options.name));
    actions.append(removeButton);
  }
  row.append(main, actions);
  return row;
}

function renderDeviceList(snap) {
  dom.deviceList.replaceChildren();
  const localHex = deviceIdHex(snap.device_id_hex || snap.device_id);
  const routing = snap.routing || {};
  const focusedHex = deviceIdHex(routing.focused_device);
  const localDevice = model.devices.find((device) => device.key === localHex);
  const localScreens = localDevice ? localDevice.screens.length : 0;
  dom.deviceList.append(
    buildDeviceRow({
      name: snap.display_name || '本机设备',
      online: true,
      revoked: false,
      focused: focusedHex === localHex,
      deviceHex: localHex,
      metaLines: [
        `本机设备 · 后台引擎 · ${localScreens} 块屏幕`,
        `设备标识 ${shortDeviceId(localHex)}`,
      ],
      canRemove: false,
    }),
  );
  for (const peer of snap.peers || []) {
    const deviceHex = deviceIdHex(peer.device_id_hex || peer.device_id);
    const online = Boolean(peer.online) && !peer.revoked;
    const statusText = peer.revoked ? '已移除 · 离线' : online ? '在线' : '离线';
    const address = peer.connected_addr || (peer.last_addrs && peer.last_addrs[0]) || '尚未缓存地址';
    dom.deviceList.append(
      buildDeviceRow({
        name: peer.display_name || `设备 ${shortDeviceId(deviceHex)}`,
        online,
        revoked: Boolean(peer.revoked),
        focused: focusedHex === deviceHex,
        deviceHex,
        metaLines: [`${statusText} · 地址 ${address}`, `设备标识 ${shortDeviceId(deviceHex)}`],
        canRemove: !peer.revoked,
      }),
    );
  }
}

function renderRoutingList(snap) {
  const routing = snap.routing || {};
  const switches = snap.switches || {};
  dom.routingList.replaceChildren();
  const rows = [
    ['鼠标所在屏', screenRef(snap, routing.pointer_device, routing.pointer_screen)],
    ['焦点屏幕', screenRef(snap, routing.focused_device, routing.focused_screen)],
    ['焦点模式', routing.focus_mode === 'Follow' ? '跟随鼠标所在屏' : '点击切换焦点屏幕'],
    ['焦点锁定', routing.focus_locked ? '开启（鼠标滑到共享边不切设备）' : '关闭'],
    ['边缘缓冲', routing.edge_buffer ? `开启（推入阈值 ${routing.edge_buffer_threshold ?? 14} px）` : '关闭'],
    ['快捷键切焦移动鼠标', routing.shortcut_move_cursor ? '开启' : '关闭'],
    ['共享边', `${model.sharedEdges.length} 条`],
    ['全局排布版本', `${snap.workspace?.rev ?? '--'}（作者 ${shortDeviceId(snap.workspace?.author_id)}）`],
    [
      '文本剪贴板同步',
      switches.allow_clipboard_sync ? (snap.clipboard_pending_offer ? '开启 · 有待拉取通知' : '开启') : '关闭',
    ],
  ];
  for (const [key, value] of rows) {
    const row = createEl('div', 'routing-row');
    row.append(createEl('dt', '', key), createEl('dd', '', value));
    dom.routingList.append(row);
  }
}

function renderApprovalBanner(snap) {
  const approvals = Array.isArray(snap.pending_approvals) ? snap.pending_approvals : [];
  dom.approvalBanner.classList.toggle('hidden', approvals.length === 0);
  dom.approvalList.replaceChildren();
  for (const item of approvals) {
    const row = createEl('div', 'approval-item');
    const id = item.device_id_hex || item.device_id;
    const addresses = item.last_addrs && item.last_addrs.length ? ` · ${item.last_addrs.join(', ')}` : '';
    row.append(createEl('span', '', `${item.display_name || '未知设备'} · ${shortDeviceId(id)}${addresses}`));
    const actions = createEl('span', 'approval-actions');
    const approveButton = createEl('button', 'btn btn-small', '同意');
    approveButton.type = 'button';
    approveButton.addEventListener('click', () => approvePendingPeer(item, true));
    const rejectButton = createEl('button', 'btn btn-small btn-danger', '拒绝');
    rejectButton.type = 'button';
    rejectButton.addEventListener('click', () => approvePendingPeer(item, false));
    actions.append(approveButton, rejectButton);
    row.append(actions);
    dom.approvalList.append(row);
  }
}

function conflictKey(notice) {
  if (!notice) return '';
  return `${notice.local_rev}:${notice.local_author}:${notice.remote_rev}:${notice.remote_author}`;
}

function renderConflictBanner() {
  const active = Boolean(conflictNotice) && conflictKey(conflictNotice) !== dismissedConflictKey;
  dom.conflictBanner.classList.toggle('hidden', !active);
  if (!active) return;
  const notice = conflictNotice;
  dom.conflictText.textContent =
    `收到更高版本 #${notice.remote_rev} 的全局排布快照，本机版本 #${notice.local_rev} 的编辑已被温和覆盖；` +
    '当前布局已同步，请确认后再继续拖动。';
}

function renderFirewallBanner() {
  const warning = Boolean(scanResult && scanResult.firewall_warning) && !firewallDismissed;
  dom.firewallBanner.classList.toggle('hidden', !warning);
  if (!warning) return;
  dom.firewallText.textContent = FIREWALL_DEFAULT;
  const guidance = scanResult.firewall_guidance;
  dom.firewallGuidance.textContent =
    guidance && guidance !== FIREWALL_DEFAULT
      ? guidance
      : '请仅在专用网络（Windows Private 配置文件 / Linux home 区域）放行 EdgeKVM TCP 24800 与 UDP 42421；运行 edgekvm firewall --print 查看放行命令。';
}

function renderScanList() {
  dom.scanList.replaceChildren();
  if (!scanResult) return;
  const peers = Array.isArray(scanResult.peers) ? scanResult.peers : [];
  if (!peers.length) {
    dom.scanHint.textContent = `已探测 ${scanResult.probed_interfaces} 个网卡，未发现附近等待配对的设备。`;
    return;
  }
  dom.scanHint.textContent = `发现 ${peers.length} 台附近设备。`;
  for (const peer of peers) {
    const row = createEl('li', 'scan-item');
    const info = createEl('div');
    info.append(createEl('span', 'device-name', peer.display_name || `设备 ${shortDeviceId(peer.device_id_hex)}`));
    const state = peer.is_trusted ? '已在信任设备群' : '等待配对';
    info.append(createEl('span', 'device-meta', `${peer.addr} · ${osLabel(peer.os_kind)} · ${state}`));
    const button = createEl('button', 'btn btn-small', peer.is_trusted ? '已在信任设备群' : '添加设备');
    button.type = 'button';
    button.disabled = Boolean(peer.is_trusted);
    button.addEventListener('click', () => startPairingFrom(peer.addr));
    row.append(info, button);
    dom.scanList.append(row);
  }
}

function renderPairingModal() {
  if (!pendingPairings.length) {
    activePairingSessionId = null;
    dom.pairingModal.classList.add('hidden');
    return;
  }
  const current = pendingPairings[0];
  const isNew = activePairingSessionId !== current.session_id;
  activePairingSessionId = current.session_id;
  dom.pairingModal.classList.remove('hidden');
  dom.pairingPeer.textContent =
    current.peer_name || shortDeviceId(current.peer_device_id_hex || current.peer_device_id);
  dom.pairingRole.textContent = current.role === 'Initiator' ? '本机发起并等待双方确认' : '对方请求加入信任设备群';
  dom.pairingCode.textContent = formatPairingCode(current.code_formatted || current.code);
  dom.pairingQueueHint.textContent =
    pendingPairings.length > 1 ? `还有 ${pendingPairings.length - 1} 个待确认配对请求` : '请在 60 秒内完成双端确认。';
  if (isNew) {
    dom.pairingReject.focus();
    setTimeout(() => {
      if (
        !dom.pairingModal.classList.contains('hidden') &&
        activePairingSessionId === current.session_id &&
        document.activeElement !== dom.pairingReject &&
        document.activeElement !== dom.pairingAccept
      ) {
        dom.pairingReject.focus();
      }
    }, 0);
  }
}

function mergePendingPairing(summary) {
  if (!summary || summary.session_id === undefined) return;
  if (answeredPairings.has(summary.session_id)) return;
  if (!pendingPairings.some((item) => item.session_id === summary.session_id)) {
    pendingPairings = [summary, ...pendingPairings];
  }
  renderPairingModal();
}

function handleActionResult(result) {
  if (!result || typeof result !== 'object') return;
  if (result.workspace && result.peers) {
    applySnapshot(result);
    return;
  }
  if (result.placements && result.groups && result.shared_edges) {
    snapshot = { ...snapshot, workspace: result };
    model = buildModel(snapshot);
    renderAll();
    return;
  }
  if (result.session_id !== undefined && result.code !== undefined) {
    mergePendingPairing(result);
  }
}

async function refreshState() {
  if (!api) return;
  if (refreshInFlight) {
    refreshQueued = true;
    return;
  }
  refreshInFlight = true;
  try {
    const state = await api.getState();
    applySnapshot(state);
  } catch (err) {
    handleError(err);
  } finally {
    refreshInFlight = false;
    if (refreshQueued) {
      refreshQueued = false;
      refreshState();
    }
  }
}

function scheduleRefresh() {
  if (refreshDebounce) return;
  refreshDebounce = setTimeout(() => {
    refreshDebounce = null;
    refreshState();
  }, 40);
}

function connectEvents() {
  if (!api) return;
  if (sseSource) {
    sseSource.onerror = null;
    try {
      sseSource.close();
    } catch (_err) {
      // 已关闭时忽略。
    }
    sseSource = null;
  }
  const source = api.openEvents({
    onSnapshot: (payload) => {
      sseOpen = true;
      setSseStatus(true);
      applySnapshot(payload);
    },
    onDaemonEvent: (event) => handleDaemonEvent(event),
    onOpen: () => {
      sseOpen = true;
      sseRetryMs = 1000;
      setSseStatus(true);
    },
    onError: (failedSource) => {
      sseOpen = false;
      try {
        failedSource.close();
      } catch (_err) {
        // 已关闭时忽略。
      }
      if (sseSource === failedSource) sseSource = null;
      if (!api) return;
      setSseStatus(false, '实时连接断开，正在重连…');
      scheduleReconnect();
    },
  });
  sseSource = source;
}

function scheduleReconnect() {
  if (reconnectTimer || !api) return;
  const delay = sseRetryMs;
  sseRetryMs = Math.min(5000, sseRetryMs + 1000);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    if (!api) return;
    connectEvents();
    refreshState();
  }, delay);
}

function stopRealtime() {
  if (sseSource) {
    sseSource.onerror = null;
    try {
      sseSource.close();
    } catch (_err) {
      // 已关闭时忽略。
    }
    sseSource = null;
  }
  sseOpen = false;
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (pollTimer) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
  if (refreshDebounce) {
    clearTimeout(refreshDebounce);
    refreshDebounce = null;
  }
}

function startWithToken(token) {
  stopRealtime();
  hideGlobalNotice();
  dom.tokenError.classList.add('hidden');
  api = new ControlApi(token);
  setSseStatus(false, '连接中…');
  connectEvents();
  refreshState();
  pollTimer = setInterval(() => {
    if (!sseOpen && api) refreshState();
  }, 6000);
}

function handleError(err) {
  if (!err) return;
  if (err.status === 401 || err.status === 403) {
    stopRealtime();
    clearStoredToken();
    api = null;
    setSseStatus(false, '等待口令');
    dom.tokenGate.classList.remove('hidden');
    dom.tokenError.textContent =
      err.status === 401
        ? '控制口令无效或已过期，请重新粘贴启动日志中的控制口令。'
        : '当前来源不被本机控制界面接受，请使用启动日志中的回环地址打开。';
    dom.tokenError.classList.remove('hidden');
    return;
  }
  showGlobalNotice(err.message || String(err));
  setStatus(`操作失败：${err.message || err}`);
}

function handleDaemonEvent(event) {
  if (event && typeof event === 'object') {
    if (event.PairingRequested) {
      mergePendingPairing(event.PairingRequested);
    } else if (event.LayoutConflict) {
      conflictNotice = event.LayoutConflict;
      renderConflictBanner();
    } else if (event.PairingFailed) {
      setStatus(`配对失败：${event.PairingFailed.reason || '握手未完成'}`);
    } else if (event.PairingCompleted) {
      const name = event.PairingCompleted.peer_name || shortDeviceId(event.PairingCompleted.peer_device_id);
      setStatus(`已与「${name}」完成配对并加入信任设备群。`);
    } else if (event.PeerConnected) {
      setStatus(`设备「${shortDeviceId(event.PeerConnected.device_id)}」已上线。`);
    } else if (event.PeerDisconnected) {
      setStatus(`设备已离线：${event.PeerDisconnected.reason || '连接断开'}`);
    }
  }
  scheduleRefresh();
}

async function switchFocusTo(deviceHex) {
  if (!api) return;
  try {
    const result = await api.switchFocus(deviceHex);
    handleActionResult(result);
    setStatus('已切换焦点屏幕。');
  } catch (err) {
    handleError(err);
  }
}

async function removePeer(deviceHex, name) {
  if (!api) return;
  if (
    typeof window.confirm === 'function' &&
    !window.confirm(`确定从信任设备群移除「${name}」？移除会同步到全群。`)
  ) {
    return;
  }
  try {
    const result = await api.removePeer(deviceHex);
    handleActionResult(result);
    setStatus(`已移除设备「${name}」，全群同步生效。`);
  } catch (err) {
    handleError(err);
  }
}

async function handleLeaveGroup() {
  if (!api) return;
  if (
    typeof window.confirm === 'function' &&
    !window.confirm('确定退出当前信任设备群？之后重新加入需要再次核对 6 位配对码。')
  ) {
    return;
  }
  try {
    const result = await api.leaveGroup();
    handleActionResult(result);
    setStatus('已退出信任设备群。');
  } catch (err) {
    handleError(err);
  }
}

async function approvePendingPeer(item, accept) {
  if (!api) return;
  const deviceHex = deviceIdHex(item.device_id_hex || item.device_id);
  try {
    const result = await api.approvePeer(deviceHex, accept);
    handleActionResult(result);
    setStatus(accept ? `已同意「${item.display_name}」加入信任设备群。` : `已拒绝「${item.display_name}」加入。`);
  } catch (err) {
    handleError(err);
  }
}

async function updateSwitch(field, value, checkbox) {
  if (!api) return;
  try {
    const result = await api.updateSwitches({ [field]: value });
    handleActionResult(result);
    setStatus(`已更新本机开关：${SWITCH_LABELS[field]}`);
  } catch (err) {
    if (checkbox && snapshot && snapshot.switches) {
      checkbox.checked = Boolean(snapshot.switches[field]);
    }
    handleError(err);
  }
}

async function updateRouting(patch, statusText) {
  if (!api) return;
  try {
    const result = await api.updateRouting(patch);
    handleActionResult(result);
    setStatus(statusText);
  } catch (err) {
    handleError(err);
    if (snapshot) applySnapshot(snapshot);
  }
}

async function handleScan() {
  if (!api) return;
  dom.scanButton.disabled = true;
  dom.scanHint.textContent = '正在扫描附近设备…';
  firewallDismissed = false;
  try {
    scanResult = await api.scanNearby();
    renderScanList();
    renderFirewallBanner();
    setStatus(
      `扫描完成：发现 ${(scanResult.peers || []).length} 台附近设备，已探测 ${scanResult.probed_interfaces} 个网卡。`,
    );
  } catch (err) {
    dom.scanHint.textContent = '扫描失败，请检查后台引擎网络状态。';
    handleError(err);
  } finally {
    dom.scanButton.disabled = false;
  }
}

async function startPairingFrom(target) {
  if (!api) return;
  const trimmed = String(target || '').trim();
  if (!trimmed) {
    dom.pairingHint.textContent = '请输入对方局域网地址（IP、IP:端口 或 .local 名称）。';
    return;
  }
  dom.pairingHint.textContent = `正在向 ${trimmed} 发起配对握手…`;
  try {
    const summary = await api.startPairing(trimmed);
    mergePendingPairing(summary);
    dom.pairingHint.textContent = '已生成 6 位配对码，请在弹窗中与对方屏幕核对。';
    setStatus(`已向 ${summary.peer_name || trimmed} 发起配对，等待双方核对配对码。`);
    await refreshState();
  } catch (err) {
    dom.pairingHint.textContent = `配对发起失败：${err.message}`;
    handleError(err);
  }
}

async function respondPairing(accept) {
  if (!api || !pendingPairings.length) return;
  const current = pendingPairings[0];
  dom.pairingReject.disabled = true;
  dom.pairingAccept.disabled = true;
  try {
    const result = await api.respondPairing(current.session_id, accept);
    answeredPairings.add(current.session_id);
    const remaining = [];
    for (const item of pendingPairings) {
      if (item.session_id !== current.session_id) remaining.push(item);
    }
    pendingPairings = remaining;
    activePairingSessionId = null;
    handleActionResult(result);
    renderPairingModal();
    setStatus(
      accept ? `已确认与「${current.peer_name || '对方设备'}」的配对。` : '已拒绝本次配对请求。',
    );
  } catch (err) {
    handleError(err);
    await refreshState();
  } finally {
    dom.pairingReject.disabled = false;
    dom.pairingAccept.disabled = false;
  }
}

async function handleDragEnd(deviceKey, x, y) {
  if (!api) {
    if (canvas) canvas.setModel(model);
    return;
  }
  const device = model.devices.find((item) => item.key === deviceKey);
  const deviceName = device ? device.displayName : shortDeviceId(deviceKey);
  if (snapshot && snapshot.workspace) {
    const placements = (snapshot.workspace.placements || []).map((placement) =>
      deviceIdHex(placement.device_id) === deviceKey ? { ...placement, x, y } : placement,
    );
    snapshot = { ...snapshot, workspace: { ...snapshot.workspace, placements } };
    model = buildModel(snapshot);
    if (canvas) canvas.setModel(model);
  }
  try {
    const workspace = await api.dragDevice(deviceKey, x, y);
    if (snapshot) {
      snapshot = { ...snapshot, workspace };
      model = buildModel(snapshot);
      renderAll();
    }
    let edges = 0;
    for (const edge of model.sharedEdges) {
      if (edge.aDevice === deviceKey || edge.bDevice === deviceKey) edges += 1;
    }
    if (edges === 0) {
      setStatus(`「${deviceName}」已拖开悬空：当前 0 条共享边，仍可用快捷键切焦或同步文本剪贴板。`);
    } else {
      setStatus(`「${deviceName}」已贴靠：当前形成 ${edges} 条共享边，后台引擎已完成防重叠校验。`);
    }
  } catch (err) {
    handleError(err);
    await refreshState();
  }
}

function handleTokenSubmit(event) {
  event.preventDefault();
  const token = dom.tokenInput.value.trim();
  if (!token) {
    dom.tokenError.textContent = '请输入控制口令。';
    dom.tokenError.classList.remove('hidden');
    return;
  }
  storeToken(token);
  dom.tokenInput.value = '';
  dom.tokenGate.classList.add('hidden');
  dom.tokenError.classList.add('hidden');
  startWithToken(token);
}

function bindUi() {
  dom.tokenForm.addEventListener('submit', handleTokenSubmit);
  dom.scanButton.addEventListener('click', handleScan);
  dom.manualPairForm.addEventListener('submit', (event) => {
    event.preventDefault();
    const target = dom.manualTarget.value;
    startPairingFrom(target).then(() => {
      if (dom.pairingHint.textContent.startsWith('已生成')) dom.manualTarget.value = '';
    });
  });
  dom.firewallDismiss.addEventListener('click', () => {
    firewallDismissed = true;
    renderFirewallBanner();
  });
  dom.conflictDismiss.addEventListener('click', () => {
    if (conflictNotice) dismissedConflictKey = conflictKey(conflictNotice);
    dom.conflictBanner.classList.add('hidden');
  });
  dom.globalNoticeDismiss.addEventListener('click', hideGlobalNotice);
  dom.leaveGroup.addEventListener('click', handleLeaveGroup);

  dom.modeClick.addEventListener('click', () =>
    updateRouting({ focus_mode: 'Click' }, '焦点模式：点击切换焦点屏幕。'),
  );
  dom.modeFollow.addEventListener('click', () =>
    updateRouting({ focus_mode: 'Follow' }, '焦点模式：跟随鼠标所在屏。'),
  );
  dom.toggleFocusLock.addEventListener('click', () => {
    const next = !(snapshot && snapshot.routing && snapshot.routing.focus_locked);
    updateRouting({ focus_locked: next }, next ? '已开启焦点锁定：鼠标滑到共享边不会切换设备。' : '已关闭焦点锁定。');
  });
  dom.toggleEdgeBuffer.addEventListener('click', () => {
    const next = !(snapshot && snapshot.routing && snapshot.routing.edge_buffer);
    updateRouting({ edge_buffer: next }, next ? '已开启边缘缓冲。' : '已关闭边缘缓冲。');
  });
  dom.toggleShortcutMove.addEventListener('click', () => {
    const next = !(snapshot && snapshot.routing && snapshot.routing.shortcut_move_cursor);
    updateRouting(
      { shortcut_move_cursor: next },
      next ? '快捷键切换焦点屏幕时会移动鼠标。' : '快捷键切换焦点屏幕时仅切换键盘焦点。',
    );
  });

  const switchBindings = [
    [dom.swAllowDiscovery, 'allow_discovery_and_pairing'],
    [dom.swPauseSharing, 'pause_local_sharing'],
    [dom.swAllowIncoming, 'allow_incoming_control'],
    [dom.swAllowClipboard, 'allow_clipboard_sync'],
    [dom.swAllowIntroduced, 'allow_peer_introduced_join'],
  ];
  for (const [checkbox, field] of switchBindings) {
    checkbox.addEventListener('change', () => updateSwitch(field, checkbox.checked, checkbox));
  }

  dom.pairingReject.addEventListener('click', () => respondPairing(false));
  dom.pairingAccept.addEventListener('click', () => respondPairing(true));
  document.addEventListener(
    'keydown',
    (event) => {
      if (dom.pairingModal.classList.contains('hidden')) return;
      if (event.key !== 'Enter') return;
      // 回车永远不确认配对：焦点在「拒绝」时视为拒绝，焦点在其它位置时拉回「拒绝」。
      event.preventDefault();
      event.stopPropagation();
      if (document.activeElement === dom.pairingReject) {
        respondPairing(false);
      } else {
        dom.pairingReject.focus();
      }
    },
    true,
  );
}

function init() {
  cacheDom();
  canvas = new WorkspaceCanvas(dom.stageCanvas, {
    onStatus: (text) => setStatus(text),
    onDragEnd: (deviceKey, x, y) => handleDragEnd(deviceKey, x, y),
  });
  bindUi();
  const token = bootstrapToken();
  if (token) {
    dom.tokenGate.classList.add('hidden');
    startWithToken(token);
  } else {
    dom.tokenGate.classList.remove('hidden');
    setSseStatus(false, '等待口令');
    dom.tokenInput.focus();
  }
}

init();
