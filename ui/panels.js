// EdgeKVM 控制界面面板渲染模块：模型构建、状态芯片、设备与扫描列表、开关路由与提示条。

import { deviceIdHex, shortDeviceId } from './api.js';
import {
  FIREWALL_DEFAULT,
  MAX_CLIPBOARD_MB,
  MIN_CLIPBOARD_MB,
  bytesToMb,
  createEl,
  dom,
  osLabel,
  state,
} from './state.js';

export function buildModel(snap) {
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

export function screenRef(deviceIdValue, screenIdValue) {
  const key = deviceIdHex(deviceIdValue);
  const device = state.model.devices.find((item) => item.key === key);
  const name = device ? device.displayName : `设备 ${shortDeviceId(key)}`;
  return `${name} · ${screenIdValue || '--'}`;
}

export function renderAll() {
  if (!state.snapshot) return;
  renderStatusChips(state.snapshot);
  renderRoutingControls(state.snapshot);
  renderSwitches(state.snapshot);
  renderDeviceList(state.snapshot);
  renderRoutingList(state.snapshot);
  renderApprovalBanner(state.snapshot);
  renderConflictBanner();
  renderLimitationBanner(state.snapshot);
  dom.layoutMeta.textContent = `全局排布版本 ${state.snapshot.workspace?.rev ?? '--'}`;
  if (state.canvas) {
    if (state.pendingDrag) {
      state.canvas.setModel(state.model, { pendingPosition: state.pendingDrag });
    } else {
      state.canvas.setModel(state.model);
    }
  }
}

function renderStatusChips(snap) {
  let onlineCount = 0;
  for (const device of state.model.devices) {
    if (device.online) onlineCount += 1;
  }
  dom.onlineChip.textContent = `${onlineCount} 台设备在线`;
  dom.edgeChip.textContent = `${state.model.sharedEdges.length} 条共享边`;
  const routing = snap.routing || {};
  dom.focusChip.textContent = `焦点屏幕：${screenRef(routing.focused_device, routing.focused_screen)}`;
  dom.pointerChip.textContent = `鼠标所在屏：${screenRef(routing.pointer_device, routing.pointer_screen)}`;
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
  const mb = bytesToMb(snap.clipboard_max_bytes);
  if (dom.clipboardMaxMb && document.activeElement !== dom.clipboardMaxMb) {
    dom.clipboardMaxMb.value = String(mb);
  }
  if (dom.clipboardMaxHint) {
    dom.clipboardMaxHint.textContent =
      `当前上限 ${mb} MB（允许范围 ${MIN_CLIPBOARD_MB}–${MAX_CLIPBOARD_MB} MB）。`;
  }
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
  focusButton.addEventListener('click', () => state.actions.switchFocusTo(options.deviceHex));
  actions.append(focusButton);
  if (options.canRemove) {
    const removeButton = createEl('button', 'btn btn-small btn-danger', '移除');
    removeButton.type = 'button';
    removeButton.addEventListener('click', () => state.actions.removePeer(options.deviceHex, options.name));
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
  const localDevice = state.model.devices.find((device) => device.key === localHex);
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
    ['鼠标所在屏', screenRef(routing.pointer_device, routing.pointer_screen)],
    ['焦点屏幕', screenRef(routing.focused_device, routing.focused_screen)],
    ['焦点模式', routing.focus_mode === 'Follow' ? '跟随鼠标所在屏' : '点击切换焦点屏幕'],
    ['焦点锁定', routing.focus_locked ? '开启（鼠标滑到共享边不切设备）' : '关闭'],
    ['边缘缓冲', routing.edge_buffer ? `开启（推入阈值 ${routing.edge_buffer_threshold ?? 14} px）` : '关闭'],
    ['快捷键切焦移动鼠标', routing.shortcut_move_cursor ? '开启' : '关闭'],
    ['共享边', `${state.model.sharedEdges.length} 条`],
    ['全局排布版本', `${snap.workspace?.rev ?? '--'}（作者 ${shortDeviceId(snap.workspace?.author_id)}）`],
    [
      '文本剪贴板同步',
      switches.allow_clipboard_sync ? (snap.clipboard_pending_offer ? '开启 · 有待拉取通知' : '开启') : '关闭',
    ],
    ['文本剪贴板上限', `${bytesToMb(snap.clipboard_max_bytes)} MB`],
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
    approveButton.addEventListener('click', () => state.actions.approvePendingPeer(item, true));
    const rejectButton = createEl('button', 'btn btn-small btn-danger', '拒绝');
    rejectButton.type = 'button';
    rejectButton.addEventListener('click', () => state.actions.approvePendingPeer(item, false));
    actions.append(approveButton, rejectButton);
    row.append(actions);
    dom.approvalList.append(row);
  }
}

export function conflictKey(notice) {
  if (!notice) return '';
  return `${notice.local_rev}:${notice.local_author}:${notice.remote_rev}:${notice.remote_author}`;
}

export function renderConflictBanner() {
  const notice = state.conflictNotice;
  const active = Boolean(notice) && conflictKey(notice) !== state.dismissedConflictKey;
  dom.conflictBanner.classList.toggle('hidden', !active);
  if (!active) return;
  dom.conflictText.textContent =
    `收到更高版本 #${notice.remote_rev} 的全局排布快照，本机版本 #${notice.local_rev} 的编辑已被温和覆盖；` +
    '当前布局已同步，请确认后再继续拖动。';
}

export function renderFirewallBanner() {
  const warning = Boolean(state.scanResult && state.scanResult.firewall_warning) && !state.firewallDismissed;
  dom.firewallBanner.classList.toggle('hidden', !warning);
  if (!warning) return;
  dom.firewallText.textContent = FIREWALL_DEFAULT;
  const guidance = state.scanResult.firewall_guidance;
  dom.firewallGuidance.textContent =
    guidance && guidance !== FIREWALL_DEFAULT
      ? guidance
      : '请仅在专用网络（Windows Private 配置文件 / Linux home 区域）放行 EdgeKVM TCP 24800 与 UDP 42421；运行 edgekvm firewall --print 查看放行命令。';
}

function renderLimitationBanner(snap) {
  const caps = snap.capture_capabilities || {};
  const notice = typeof caps.limitation_notice === 'string' ? caps.limitation_notice.trim() : '';
  dom.limitationBanner.classList.toggle('hidden', !notice);
  if (notice) dom.limitationText.textContent = notice;
}

export function renderScanList() {
  dom.scanList.replaceChildren();
  if (!state.scanResult) return;
  const peers = Array.isArray(state.scanResult.peers) ? state.scanResult.peers : [];
  if (!peers.length) {
    dom.scanHint.textContent = `已探测 ${state.scanResult.probed_interfaces} 个网卡，未发现附近等待配对的设备。`;
    return;
  }
  dom.scanHint.textContent = `发现 ${peers.length} 台附近设备。`;
  for (const peer of peers) {
    const row = createEl('li', 'scan-item');
    const info = createEl('div');
    info.append(createEl('span', 'device-name', peer.display_name || `设备 ${shortDeviceId(peer.device_id_hex)}`));
    const peerState = peer.is_trusted ? '已在信任设备群' : '等待配对';
    info.append(createEl('span', 'device-meta', `${peer.addr} · ${osLabel(peer.os_kind)} · ${peerState}`));
    const button = createEl('button', 'btn btn-small', peer.is_trusted ? '已在信任设备群' : '添加设备');
    button.type = 'button';
    button.disabled = Boolean(peer.is_trusted);
    button.addEventListener('click', () => state.actions.startPairingFrom(peer.addr));
    row.append(info, button);
    dom.scanList.append(row);
  }
}
