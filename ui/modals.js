// EdgeKVM 控制界面弹窗与口令入口模块：配对码核对弹窗、配对流程与一次性口令表单。

import { shortDeviceId, storeToken } from './api.js';
import { dom, formatPairingCode, setStatus, state } from './state.js';

export function syncPendingFromSnapshot(snap) {
  const incoming = Array.isArray(snap.pending_pairings) ? snap.pending_pairings : [];
  const reported = new Set();
  const next = [];
  for (const item of incoming) {
    reported.add(item.session_id);
    if (!state.answeredPairings.has(item.session_id)) next.push(item);
  }
  for (const id of Array.from(state.answeredPairings)) {
    if (!reported.has(id)) state.answeredPairings.delete(id);
  }
  state.pendingPairings = next;
}

export function renderPairingModal() {
  if (!state.pendingPairings.length) {
    state.activePairingSessionId = null;
    dom.pairingModal.classList.add('hidden');
    return;
  }
  const current = state.pendingPairings[0];
  const isNew = state.activePairingSessionId !== current.session_id;
  state.activePairingSessionId = current.session_id;
  dom.pairingModal.classList.remove('hidden');
  dom.pairingPeer.textContent =
    current.peer_name || shortDeviceId(current.peer_device_id_hex || current.peer_device_id);
  dom.pairingRole.textContent = current.role === 'Initiator' ? '本机发起并等待双方确认' : '对方请求加入信任设备群';
  dom.pairingCode.textContent = formatPairingCode(current.code_formatted || current.code);
  dom.pairingQueueHint.textContent =
    state.pendingPairings.length > 1 ? `还有 ${state.pendingPairings.length - 1} 个待确认配对请求` : '请在 60 秒内完成双端确认。';
  if (isNew) {
    dom.pairingReject.focus();
    setTimeout(() => {
      if (
        !dom.pairingModal.classList.contains('hidden') &&
        state.activePairingSessionId === current.session_id &&
        document.activeElement !== dom.pairingReject &&
        document.activeElement !== dom.pairingAccept
      ) {
        dom.pairingReject.focus();
      }
    }, 0);
  }
}

export function mergePendingPairing(summary) {
  if (!summary || summary.session_id === undefined) return;
  if (state.answeredPairings.has(summary.session_id)) return;
  if (!state.pendingPairings.some((item) => item.session_id === summary.session_id)) {
    state.pendingPairings = [summary, ...state.pendingPairings];
  }
  renderPairingModal();
}

export async function startPairingFrom(target) {
  const api = state.api;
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
    await state.actions.refreshState();
  } catch (err) {
    dom.pairingHint.textContent = `配对发起失败：${err.message}`;
    state.actions.handleError(err);
  }
}

export async function respondPairing(accept) {
  const api = state.api;
  if (!api || !state.pendingPairings.length) return;
  const current = state.pendingPairings[0];
  dom.pairingReject.disabled = true;
  dom.pairingAccept.disabled = true;
  try {
    const result = await api.respondPairing(current.session_id, accept);
    state.answeredPairings.add(current.session_id);
    const remaining = [];
    for (const item of state.pendingPairings) {
      if (item.session_id !== current.session_id) remaining.push(item);
    }
    state.pendingPairings = remaining;
    state.activePairingSessionId = null;
    state.actions.handleActionResult(result);
    renderPairingModal();
    setStatus(accept ? `已确认与「${current.peer_name || '对方设备'}」的配对。` : '已拒绝本次配对请求。');
  } catch (err) {
    state.actions.handleError(err);
    await state.actions.refreshState();
  } finally {
    dom.pairingReject.disabled = false;
    dom.pairingAccept.disabled = false;
  }
}

export function handleTokenSubmit(event) {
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
  state.actions.startWithToken(token);
}

export function bindModalUi() {
  dom.tokenForm.addEventListener('submit', handleTokenSubmit);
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
