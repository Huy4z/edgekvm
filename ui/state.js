// EdgeKVM 控制界面共享状态、DOM 辅助与通用格式化。

export const FIREWALL_DEFAULT = '本机防火墙可能阻止发现，请放行专用网络上的 EdgeKVM 端口';

export const SWITCH_LABELS = {
  allow_discovery_and_pairing: '允许新设备发现与配对',
  pause_local_sharing: '暂停本机共享',
  allow_incoming_control: '允许接收键鼠控制',
  allow_clipboard_sync: '允许同步文本剪贴板',
  allow_peer_introduced_join: '允许群内其他设备引入新设备',
};

export const MIN_CLIPBOARD_MB = 1;
export const MAX_CLIPBOARD_MB = 64;

export const dom = {};

export const state = {
  api: null,
  snapshot: null,
  model: { devices: [], sharedEdges: [], routing: {} },
  pendingPairings: [],
  answeredPairings: new Set(),
  activePairingSessionId: null,
  scanResult: null,
  firewallDismissed: false,
  conflictNotice: null,
  dismissedConflictKey: '',
  sseSource: null,
  sseOpen: false,
  sseRetryMs: 1000,
  reconnectTimer: null,
  pollTimer: null,
  refreshDebounce: null,
  refreshInFlight: false,
  refreshQueued: false,
  hasSnapshot: false,
  autoScanDone: false,
  canvas: null,
  actions: {},
  // 等待后台引擎确认拖拽落点期间保留的乐观预览（{ requestId, key, x, y }），避免松手瞬间闪回原始目标；
  // requestId 用于丢弃过期拖拽响应，防止旧响应清掉新预览或把排布回退到旧版本。
  pendingDrag: null,
};

const DOM_IDS = [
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
  'limitationBanner',
  'limitationText',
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
  'clipboardMaxForm',
  'clipboardMaxMb',
  'clipboardMaxHint',
  'routingList',
  'pairingModal',
  'pairingPeer',
  'pairingRole',
  'pairingCode',
  'pairingQueueHint',
  'pairingReject',
  'pairingAccept',
];

export function cacheDom() {
  for (const id of DOM_IDS) dom[id] = document.getElementById(id);
}

export function createEl(tag, className, text) {
  const element = document.createElement(tag);
  if (className) element.className = className;
  if (text !== undefined) element.textContent = text;
  return element;
}

export function setStatus(text) {
  if (dom.actionStatus) dom.actionStatus.textContent = text;
}

export function showGlobalNotice(message) {
  dom.globalNoticeText.textContent = message;
  dom.globalNotice.classList.remove('hidden');
}

export function hideGlobalNotice() {
  dom.globalNotice.classList.add('hidden');
}

export function setSseStatus(connected, text) {
  dom.sseDot.className = `dot ${connected ? 'dot-green' : 'dot-amber'}`;
  dom.sseText.textContent = text || (connected ? '实时同步正常' : '未连接');
}

export function formatPairingCode(value) {
  const digits = String(value || '').replace(/\D/g, '').slice(0, 6);
  if (digits.length === 6) return `${digits.slice(0, 3)} ${digits.slice(3)}`;
  return String(value || '------');
}

export function osLabel(kind) {
  if (kind === 'Linux') return 'Linux';
  if (kind === 'Windows') return 'Windows';
  return '其他系统';
}

export function bytesToMb(bytes) {
  const value = Number(bytes);
  if (!Number.isFinite(value) || value <= 0) return 4;
  return Math.round((value / (1024 * 1024)) * 100) / 100;
}

export function formatByteSize(bytes) {
  const value = Number(bytes);
  if (!Number.isFinite(value) || value < 0) return '--';
  if (value >= 1024 * 1024) return `${Math.round((value / (1024 * 1024)) * 100) / 100} MB`;
  if (value >= 1024) return `${Math.round((value / 1024) * 10) / 10} KB`;
  return `${Math.round(value)} B`;
}
