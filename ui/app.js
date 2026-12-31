// EdgeKVM 控制界面主逻辑：口令引导、SSE 实时同步、事件分发与面板绑定。

import { ControlApi, bootstrapToken, clearStoredToken, shortDeviceId } from './api.js';
import { WorkspaceCanvas } from './canvas.js';
import {
  cacheDom,
  dom,
  formatByteSize,
  hideGlobalNotice,
  setSseStatus,
  setStatus,
  showGlobalNotice,
  state,
} from './state.js';
import {
  approvePendingPeer,
  handleClipboardMaxSubmit,
  handleDragEnd,
  handleLeaveGroup,
  handleScan,
  removePeer,
  switchFocusTo,
  updateRouting,
  updateSwitch,
} from './actions.js';
import { buildModel, conflictKey, renderAll, renderConflictBanner, renderFirewallBanner } from './panels.js';
import { bindModalUi, mergePendingPairing, renderPairingModal, startPairingFrom, syncPendingFromSnapshot } from './modals.js';

const CLIPBOARD_REJECT_NOTICES = {
  TooLarge: '内容超过本机设定的文本剪贴板上限',
  Disabled: '文本剪贴板同步当前已关闭',
  NotFound: '远端已没有这份文本剪贴板内容',
  Busy: '对方正在处理另一份文本剪贴板内容',
};

function clipboardRejectReasonText(reason) {
  return CLIPBOARD_REJECT_NOTICES[reason] || '传输被对方拒绝';
}

function showClipboardNotice(message) {
  showGlobalNotice(message);
  setStatus(message);
}

function applySnapshot(snap) {
  if (!snap || typeof snap !== 'object') return;
  state.snapshot = snap;
  syncPendingFromSnapshot(snap);
  if (snap.recent_layout_conflict) state.conflictNotice = snap.recent_layout_conflict;
  state.model = buildModel(snap);
  renderAll();
  renderPairingModal();
  if (!state.hasSnapshot) {
    state.hasSnapshot = true;
    setStatus('已连接后台引擎，实时同步中。');
  }
  if (!state.autoScanDone) {
    state.autoScanDone = true;
    handleScan();
  }
}

function handleActionResult(result) {
  if (!result || typeof result !== 'object') return;
  if (result.workspace && result.peers) {
    applySnapshot(result);
    return;
  }
  if (result.placements && result.groups && result.shared_edges) {
    state.snapshot = { ...state.snapshot, workspace: result };
    state.model = buildModel(state.snapshot);
    renderAll();
    return;
  }
  if (result.session_id !== undefined && result.code !== undefined) {
    mergePendingPairing(result);
  }
}

async function refreshState() {
  const api = state.api;
  if (!api) return;
  if (state.refreshInFlight) {
    state.refreshQueued = true;
    return;
  }
  state.refreshInFlight = true;
  try {
    const snap = await api.getState();
    applySnapshot(snap);
  } catch (err) {
    handleError(err);
  } finally {
    state.refreshInFlight = false;
    if (state.refreshQueued) {
      state.refreshQueued = false;
      refreshState();
    }
  }
}

function scheduleRefresh() {
  if (state.refreshDebounce) return;
  state.refreshDebounce = setTimeout(() => {
    state.refreshDebounce = null;
    refreshState();
  }, 40);
}

function closeSseSource() {
  if (!state.sseSource) return;
  state.sseSource.onerror = null;
  try {
    state.sseSource.close();
  } catch (_err) {
    // 已关闭时忽略。
  }
  state.sseSource = null;
}

function connectEvents() {
  const api = state.api;
  if (!api) return;
  closeSseSource();
  const source = api.openEvents({
    onSnapshot: (payload) => {
      state.sseOpen = true;
      setSseStatus(true);
      applySnapshot(payload);
    },
    onDaemonEvent: (event) => handleDaemonEvent(event),
    onOpen: () => {
      state.sseOpen = true;
      state.sseRetryMs = 1000;
      setSseStatus(true);
    },
    onError: (failedSource) => {
      state.sseOpen = false;
      try {
        failedSource.close();
      } catch (_err) {
        // 已关闭时忽略。
      }
      if (state.sseSource === failedSource) state.sseSource = null;
      if (!state.api) return;
      setSseStatus(false, '实时连接断开，正在重连…');
      scheduleReconnect();
    },
  });
  state.sseSource = source;
}

function scheduleReconnect() {
  if (state.reconnectTimer || !state.api) return;
  const delay = state.sseRetryMs;
  state.sseRetryMs = Math.min(5000, state.sseRetryMs + 1000);
  state.reconnectTimer = setTimeout(() => {
    state.reconnectTimer = null;
    if (!state.api) return;
    connectEvents();
    refreshState();
  }, delay);
}

function stopRealtime() {
  closeSseSource();
  state.sseOpen = false;
  if (state.reconnectTimer) {
    clearTimeout(state.reconnectTimer);
    state.reconnectTimer = null;
  }
  if (state.pollTimer) {
    clearInterval(state.pollTimer);
    state.pollTimer = null;
  }
  if (state.refreshDebounce) {
    clearTimeout(state.refreshDebounce);
    state.refreshDebounce = null;
  }
}

function startWithToken(token) {
  stopRealtime();
  hideGlobalNotice();
  dom.tokenError.classList.add('hidden');
  state.api = new ControlApi(token);
  state.hasSnapshot = false;
  state.autoScanDone = false;
  state.sseRetryMs = 1000;
  setSseStatus(false, '连接中…');
  connectEvents();
  refreshState();
  state.pollTimer = setInterval(() => {
    if (!state.sseOpen && state.api) refreshState();
  }, 6000);
}

function handleError(err) {
  if (!err) return;
  if (err.status === 401 || err.status === 403) {
    stopRealtime();
    clearStoredToken();
    state.api = null;
    setSseStatus(false, '等待口令');
    dom.tokenGate.classList.remove('hidden');
    dom.tokenError.textContent =
      err.status === 401
        ? '控制口令无效或已过期，请从后台引擎打开的页面或交互式终端重新获取控制口令。'
        : '当前来源不被本机控制界面接受，请使用后台引擎提供的本机回环地址打开。';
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
      state.conflictNotice = event.LayoutConflict;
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
    } else if (event.ClipboardSkipped) {
      const info = event.ClipboardSkipped;
      const byteLen = formatByteSize(info.byte_len);
      const maxBytes = formatByteSize(info.max_bytes);
      showClipboardNotice(
        `文本剪贴板内容 ${byteLen} 超过当前上限 ${maxBytes}，本次同步已跳过；可在右侧「本机功能开关」调整文本剪贴板上限。`,
      );
    } else if (event.ClipboardRejected) {
      const info = event.ClipboardRejected;
      showClipboardNotice(`文本剪贴板同步被拒绝：${clipboardRejectReasonText(info.reason)}。`);
    }
  }
  scheduleRefresh();
}

function bindUi() {
  bindModalUi();
  dom.scanButton.addEventListener('click', handleScan);
  dom.manualPairForm.addEventListener('submit', (event) => {
    event.preventDefault();
    const target = dom.manualTarget.value;
    startPairingFrom(target).then(() => {
      if (dom.pairingHint.textContent.startsWith('已生成')) dom.manualTarget.value = '';
    });
  });
  dom.firewallDismiss.addEventListener('click', () => {
    state.firewallDismissed = true;
    renderFirewallBanner();
  });
  dom.conflictDismiss.addEventListener('click', () => {
    if (state.conflictNotice) state.dismissedConflictKey = conflictKey(state.conflictNotice);
    dom.conflictBanner.classList.add('hidden');
  });
  dom.globalNoticeDismiss.addEventListener('click', hideGlobalNotice);
  dom.leaveGroup.addEventListener('click', handleLeaveGroup);
  dom.clipboardMaxForm.addEventListener('submit', handleClipboardMaxSubmit);

  dom.modeClick.addEventListener('click', () =>
    updateRouting({ focus_mode: 'Click' }, '焦点模式：点击切换焦点屏幕。'),
  );
  dom.modeFollow.addEventListener('click', () =>
    updateRouting({ focus_mode: 'Follow' }, '焦点模式：跟随鼠标所在屏。'),
  );
  dom.toggleFocusLock.addEventListener('click', () => {
    const next = !(state.snapshot && state.snapshot.routing && state.snapshot.routing.focus_locked);
    updateRouting({ focus_locked: next }, next ? '已开启焦点锁定：鼠标滑到共享边不会切换设备。' : '已关闭焦点锁定。');
  });
  dom.toggleEdgeBuffer.addEventListener('click', () => {
    const next = !(state.snapshot && state.snapshot.routing && state.snapshot.routing.edge_buffer);
    updateRouting({ edge_buffer: next }, next ? '已开启边缘缓冲。' : '已关闭边缘缓冲。');
  });
  dom.toggleShortcutMove.addEventListener('click', () => {
    const next = !(state.snapshot && state.snapshot.routing && state.snapshot.routing.shortcut_move_cursor);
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
}

function init() {
  cacheDom();
  state.canvas = new WorkspaceCanvas(dom.stageCanvas, {
    onStatus: (text) => setStatus(text),
    onDragEnd: (deviceKey, rawX, rawY, previewX, previewY) =>
      handleDragEnd(deviceKey, rawX, rawY, previewX, previewY),
  });
  state.actions = {
    startWithToken,
    refreshState,
    applySnapshot,
    handleActionResult,
    handleError,
    switchFocusTo,
    removePeer,
    approvePendingPeer,
    startPairingFrom,
  };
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
