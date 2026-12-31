// EdgeKVM 控制界面用户动作模块：设备焦点切换、移除/审批、开关路由与排布拖拽提交。

import { deviceIdHex, shortDeviceId } from './api.js';
import {
  MAX_CLIPBOARD_MB,
  MIN_CLIPBOARD_MB,
  SWITCH_LABELS,
  bytesToMb,
  dom,
  setStatus,
  showGlobalNotice,
  state,
} from './state.js';
import { buildModel, renderAll, renderFirewallBanner, renderScanList } from './panels.js';

export async function switchFocusTo(deviceHex) {
  const api = state.api;
  if (!api) return;
  try {
    const result = await api.switchFocus(deviceHex);
    state.actions.handleActionResult(result);
    setStatus('已切换焦点屏幕。');
  } catch (err) {
    state.actions.handleError(err);
  }
}

export async function removePeer(deviceHex, name) {
  const api = state.api;
  if (!api) return;
  if (
    typeof window.confirm === 'function' &&
    !window.confirm(`确定从信任设备群移除「${name}」？移除会同步到全群。`)
  ) {
    return;
  }
  try {
    const result = await api.removePeer(deviceHex);
    state.actions.handleActionResult(result);
    setStatus(`已移除设备「${name}」，全群同步生效。`);
  } catch (err) {
    state.actions.handleError(err);
  }
}

export async function handleLeaveGroup() {
  const api = state.api;
  if (!api) return;
  if (
    typeof window.confirm === 'function' &&
    !window.confirm('确定退出当前信任设备群？之后重新加入需要再次核对 6 位配对码。')
  ) {
    return;
  }
  try {
    const result = await api.leaveGroup();
    state.actions.handleActionResult(result);
    setStatus('已退出信任设备群。');
  } catch (err) {
    state.actions.handleError(err);
  }
}

export async function approvePendingPeer(item, accept) {
  const api = state.api;
  if (!api) return;
  const deviceHex = deviceIdHex(item.device_id_hex || item.device_id);
  try {
    const result = await api.approvePeer(deviceHex, accept);
    state.actions.handleActionResult(result);
    setStatus(accept ? `已同意「${item.display_name}」加入信任设备群。` : `已拒绝「${item.display_name}」加入。`);
  } catch (err) {
    state.actions.handleError(err);
  }
}

export async function updateSwitch(field, value, checkbox) {
  const api = state.api;
  if (!api) return;
  try {
    const result = await api.updateSwitches({ [field]: value });
    state.actions.handleActionResult(result);
    setStatus(`已更新本机开关：${SWITCH_LABELS[field]}`);
  } catch (err) {
    if (checkbox && state.snapshot && state.snapshot.switches) {
      checkbox.checked = Boolean(state.snapshot.switches[field]);
    }
    state.actions.handleError(err);
  }
}

export async function updateRouting(patch, statusText) {
  const api = state.api;
  if (!api) return;
  try {
    const result = await api.updateRouting(patch);
    state.actions.handleActionResult(result);
    setStatus(statusText);
  } catch (err) {
    state.actions.handleError(err);
    if (state.snapshot) state.actions.applySnapshot(state.snapshot);
  }
}

export async function handleClipboardMaxSubmit(event) {
  if (event) event.preventDefault();
  const api = state.api;
  if (!api) return;
  const raw = String(dom.clipboardMaxMb.value || '').trim();
  const mb = Number(raw);
  if (!raw || !Number.isFinite(mb) || mb < MIN_CLIPBOARD_MB || mb > MAX_CLIPBOARD_MB) {
    const message = `文本剪贴板上限需为 ${MIN_CLIPBOARD_MB}–${MAX_CLIPBOARD_MB} MB 之间的数字。`;
    showGlobalNotice(message);
    setStatus(message);
    if (state.snapshot) dom.clipboardMaxMb.value = String(bytesToMb(state.snapshot.clipboard_max_bytes));
    return;
  }
  const bytes = Math.round(mb * 1024 * 1024);
  try {
    const result = await api.updateRouting({ clipboard_max_bytes: bytes });
    state.actions.handleActionResult(result);
    setStatus(`已更新文本剪贴板上限：${bytesToMb(bytes)} MB。`);
  } catch (err) {
    state.actions.handleError(err);
    if (state.snapshot) dom.clipboardMaxMb.value = String(bytesToMb(state.snapshot.clipboard_max_bytes));
  }
}

export async function handleScan() {
  const api = state.api;
  if (!api) return;
  dom.scanButton.disabled = true;
  dom.scanHint.textContent = '正在扫描附近设备…';
  state.firewallDismissed = false;
  try {
    state.scanResult = await api.scanNearby();
    renderScanList();
    renderFirewallBanner();
    setStatus(
      `扫描完成：发现 ${(state.scanResult.peers || []).length} 台附近设备，已探测 ${state.scanResult.probed_interfaces} 个网卡。`,
    );
  } catch (err) {
    dom.scanHint.textContent = '扫描失败，请检查后台引擎网络状态。';
    state.actions.handleError(err);
  } finally {
    dom.scanButton.disabled = false;
  }
}

// 每次拖拽提交分配单调递增序号；pendingDrag 记住归属序号、设备与乐观预览坐标。
// 只有归属当前最新拖拽的响应/失败才允许清空 pendingDrag 或回写工作区，
// 防止旧请求晚到把界面排布回退到旧版本（见 Issue #26 审查 P1）。
let dragRequestSeq = 0;

function workspaceRevision(snapshot) {
  return snapshot && snapshot.workspace ? Number(snapshot.workspace.rev ?? 0) : 0;
}

function isLatestDragRequest(requestId) {
  return Boolean(state.pendingDrag) && state.pendingDrag.requestId === requestId;
}

export async function handleDragEnd(deviceKey, x, y, previewX, previewY) {
  const api = state.api;
  const previewXy = Number.isFinite(previewX) && Number.isFinite(previewY) ? { x: previewX, y: previewY } : { x, y };
  dragRequestSeq += 1;
  const requestId = dragRequestSeq;
  if (!api) {
    state.pendingDrag = null;
    if (state.canvas) state.canvas.setModel(state.model);
    return;
  }
  const device = state.model.devices.find((item) => item.key === deviceKey);
  const deviceName = device ? device.displayName : shortDeviceId(deviceKey);
  // 请求只携带原始目标 (x, y)，但等待后台确认期间画布继续显示已解析的乐观预览
  // （含实时共享边），不把原始目标写进 snapshot 造成松手瞬间闪回重叠位置。
  state.pendingDrag = { requestId, key: deviceKey, x: previewXy.x, y: previewXy.y };
  if (state.canvas) state.canvas.setModel(state.model, { pendingPosition: state.pendingDrag });
  try {
    const workspace = await api.dragDevice(deviceKey, x, y);
    const isLatest = isLatestDragRequest(requestId);
    if (isLatest) state.pendingDrag = null;
    const incomingRev = workspace && Number.isFinite(workspace.rev) ? workspace.rev : null;
    const currentRev = workspaceRevision(state.snapshot);
    // 过期响应（其后有更新的拖拽在途）或版本号低于/等于当前工作区时一律丢弃，
    // 不回写旧排布，也不清掉更新拖拽的乐观预览。
    if (!isLatest || (incomingRev !== null && incomingRev <= currentRev)) {
      if (isLatest && state.canvas) state.canvas.setModel(state.model);
      return;
    }
    if (state.snapshot) {
      state.snapshot = { ...state.snapshot, workspace };
      state.model = buildModel(state.snapshot);
      renderAll();
    } else if (state.canvas) {
      state.canvas.setModel(state.model);
    }
    let edges = 0;
    for (const edge of state.model.sharedEdges) {
      if (edge.aDevice === deviceKey || edge.bDevice === deviceKey) edges += 1;
    }
    if (edges === 0) {
      setStatus(`「${deviceName}」已拖开悬空：当前 0 条共享边，仍可用快捷键切焦或同步文本剪贴板。`);
    } else {
      setStatus(`「${deviceName}」已贴靠：当前形成 ${edges} 条共享边，后台引擎已完成防重叠校验。`);
    }
  } catch (err) {
    const isLatest = isLatestDragRequest(requestId);
    // 旧请求失败绝不能清掉更新拖拽的 pendingDrag 预览，也不触发刷新去覆盖它。
    if (!isLatest) return;
    state.pendingDrag = null;
    if (state.canvas) state.canvas.setModel(state.model);
    state.actions.handleError(err);
    await state.actions.refreshState();
  }
}
