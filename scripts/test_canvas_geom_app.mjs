// EdgeKVM 控制界面拖拽生产接线回归（在独立子进程运行，避免 ui/app.js 的 init() 与主测试共享模块缓存）。
//
// 真实加载 ui/app.js（含 init()、WorkspaceCanvas 回调、actions.handleDragEnd），用最小 DOM/EventSource
// 桩 + 本地回环 HTTP server 模拟后台引擎；拖拽响应被挂起，确认松手后、后台响应前的画布显示
// 仍是已解析的乐观预览（100,70）且请求体是原始目标（78,0），随后显式放行响应并检查最终落点。
// 同时覆盖：
//   - 并发拖拽竞态（P1）：旧请求先回不清新预览；新响应先回旧响应不回退；旧请求失败不清新预览；
//   - 生产画布共享边绘制（P2）：画布 ctx 记录实际绘制的共享边线段，daemon 响应带真实 shared_edges；
//   - 真实 ui/index.html 解析出的 DOM 夹具（P2）：缺失必需控件直接报错，绝不捏造；
// 任何断言失败即非零退出，由 scripts/test_canvas_geom.mjs 断言。

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { computeSharedEdges, snapDevice } from '../ui/geometry.js';
import { parseHtmlById } from './html_fixture.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..');

const key = (n) => String(n).padStart(2, '0').repeat(32);
const DEVICES = [
  { key: key(1), name: 'A', screenId: 'a' },
  { key: key(2), name: 'B', screenId: 'b' },
  { key: key(3), name: 'C', screenId: 'm' },
];
const SCREEN_SIZE = 100;
const screenOf = (id) => ({ id, x: 0, y: 0, w: SCREEN_SIZE, h: SCREEN_SIZE });
const deviceModel = (entry, x, y) => ({
  key: entry.key,
  online: true,
  x,
  y,
  screens: [screenOf(entry.screenId)],
});

/** 记录画布 ctx 实际绘制调用的模拟 2D 上下文（用于断言生产 canvas.js 真的绘制了共享边）。 */
function createRecordingCtx() {
  const ctx = {
    strokeStyle: '',
    fillStyle: '',
    lineWidth: 1,
    font: '',
    textAlign: 'left',
    textBaseline: 'alphabetic',
    strokes: [],
    fills: [],
    texts: [],
    _segments: [],
    _cur: null,
  };
  ctx.measureText = (text) => ({ width: String(text).length * 6 });
  // render() 每次绘制都以 setTransform 开头：以此为帧边界，只保留最近一帧的绘制记录。
  ctx.setTransform = () => {
    ctx.strokes = [];
    ctx.fills = [];
    ctx.texts = [];
  };
  ctx.save = () => {};
  ctx.restore = () => {};
  ctx.clip = () => {};
  ctx.rect = () => {};
  ctx.setLineDash = () => {};
  ctx.beginPath = () => {
    ctx._segments = [];
    ctx._cur = null;
  };
  ctx.moveTo = (x, y) => {
    ctx._cur = [x, y];
  };
  ctx.lineTo = (x, y) => {
    if (ctx._cur) ctx._segments.push([ctx._cur[0], ctx._cur[1], x, y]);
    ctx._cur = [x, y];
  };
  ctx.arc = () => {};
  ctx.stroke = () => {
    ctx.strokes.push({
      strokeStyle: ctx.strokeStyle,
      lineWidth: ctx.lineWidth,
      segments: ctx._segments.map((seg) => seg.slice()),
    });
  };
  ctx.fill = () => {};
  ctx.fillRect = (x, y, w, h) => {
    ctx.fills.push({ fillStyle: ctx.fillStyle, x, y, w, h });
  };
  ctx.strokeRect = (x, y, w, h) => {
    ctx.strokes.push({ strokeStyle: ctx.strokeStyle, lineWidth: ctx.lineWidth, rect: [x, y, w, h] });
  };
  ctx.fillText = (text, x, y) => {
    ctx.texts.push({ text: String(text), fillStyle: ctx.fillStyle, x, y });
  };
  return ctx;
}

class FakeElement {
  constructor(spec = {}) {
    this.id = spec.id || '';
    this.tagName = String(spec.tag || 'DIV').toUpperCase();
    this.textContent = '';
    this.className = spec.class || '';
    this.disabled = false;
    this.checked = false;
    this.value = '';
    this.attributes = {};
    this.listeners = {};
    const set = new Set();
    this.classList = {
      add: (name) => set.add(name),
      remove: (name) => set.delete(name),
      contains: (name) => set.has(name),
      toggle: (name, force) => {
        const on = force === undefined ? !set.has(name) : Boolean(force);
        if (on) set.add(name);
        else set.delete(name);
      },
    };
  }
  addEventListener(type, fn) {
    (this.listeners[type] ||= []).push(fn);
  }
  dispatch(type, event) {
    for (const fn of this.listeners[type] || []) fn(event);
  }
  focus() {
    globalThis.document.activeElement = this;
  }
  append() {}
  setAttribute(name, value) {
    this.attributes[name] = String(value);
  }
  getAttribute(name) {
    return this.attributes[name] ?? null;
  }
  replaceChildren() {}
  getBoundingClientRect() {
    return { width: this.clientWidth || 640, height: this.clientHeight || 420, left: 0, top: 0 };
  }
  getContext() {
    if (!this._ctx) this._ctx = createRecordingCtx();
    return this._ctx;
  }
  setPointerCapture() {}
  releasePointerCapture() {}
}

// 复用与主测试同一份 HTML 解析器：只把真实 ui/index.html 中活 DOM 元素建出来；
// 任何必需 id 缺失都直接抛错失败，不再凭空捏造控件。
const html = fs.readFileSync(path.join(root, 'ui/index.html'), 'utf8');
const parsedById = parseHtmlById(html);
const elements = {};
const getElement = (id) => {
  const spec = parsedById.get(id);
  if (!spec) throw new Error(`ui/index.html missing element #${id}`);
  if (!elements[id]) elements[id] = new FakeElement({ id, tag: spec.tag, class: spec.class });
  return elements[id];
};
getElement('stageCanvas').clientWidth = 1920;
getElement('stageCanvas').clientHeight = 1080;

const documentListeners = {};
globalThis.document = {
  activeElement: null,
  // 真实 ui/index.html 解析出的 id 集合之外一律视为缺失控件：直接抛错失败，不再捏造。
  getElementById: (id) => getElement(id),
  createElement: (tag) => new FakeElement({ tag }),
  addEventListener: (type, fn) => {
    (documentListeners[type] ||= []).push(fn);
  },
};

class FakeEventSource {
  constructor(url) {
    this.url = url;
    this.listeners = {};
    this.onopen = null;
    this.onerror = null;
  }
  addEventListener(type, fn) {
    (this.listeners[type] ||= []).push(fn);
  }
  close() {}
}
globalThis.EventSource = FakeEventSource;

globalThis.window = {
  location: { hash: '#token=live-test-token', pathname: '/', search: '' },
  history: { replaceState() {} },
  sessionStorage: {
    store: {},
    getItem(k) {
      return this.store[k] || '';
    },
    setItem(k, v) {
      this.store[k] = v;
    },
    removeItem(k) {
      delete this.store[k];
    },
  },
  addEventListener() {},
  devicePixelRatio: 1,
  confirm: () => true,
};
globalThis.ResizeObserver = class {
  observe() {}
};

const groups = DEVICES.map((entry) => ({
  device_id: entry.key,
  primary: entry.screenId,
  online: true,
  screens: [screenOf(entry.screenId)],
}));

const snapshot = {
  device_id_hex: key(3),
  display_name: '本机',
  workspace: {
    rev: 1,
    author_id: key(3),
    placements: [
      { device_id: key(1), x: 0, y: 0 },
      { device_id: key(2), x: 100, y: -30 },
      { device_id: key(3), x: 300, y: 300 },
    ],
    groups,
    shared_edges: [],
  },
  peers: [
    { device_id_hex: key(1), display_name: 'A', online: true },
    { device_id_hex: key(2), display_name: 'B', online: true },
  ],
  routing: { pointer_device: key(1), pointer_screen: 'a', pointer_xy: [10, 10], focused_device: key(1), focused_screen: 'a' },
  switches: {
    allow_discovery_and_pairing: true,
    pause_local_sharing: false,
    allow_incoming_control: true,
    allow_clipboard_sync: true,
    allow_peer_introduced_join: true,
  },
  clipboard_max_bytes: 4 * 1024 * 1024,
  pending_pairings: [],
  pending_approvals: [],
  capture_capabilities: {},
};

/** 模拟后台引擎的全局排布：按真实 snapDevice/computeSharedEdges 计算响应。 */
const daemon = {
  placements: {
    [key(1)]: [0, 0],
    [key(2)]: [100, -30],
    [key(3)]: [300, 300],
  },
  rev: 1,
};

function buildWorkspace(rev, placements) {
  const models = DEVICES.map((entry) => deviceModel(entry, placements[entry.key][0], placements[entry.key][1]));
  const sharedEdges = computeSharedEdges(models).map((edge) => ({
    id: edge.id,
    vertical: edge.vertical,
    pos: edge.pos,
    x1: edge.x1,
    y1: edge.y1,
    x2: edge.x2,
    y2: edge.y2,
    length: edge.length,
    a_device: edge.aDevice,
    a_screen: edge.aScreen,
    a_side: edge.aSide,
    b_device: edge.bDevice,
    b_screen: edge.bScreen,
    b_side: edge.bSide,
  }));
  return {
    rev,
    author_id: key(3),
    placements: DEVICES.map((entry) => ({
      device_id: entry.key,
      x: placements[entry.key][0],
      y: placements[entry.key][1],
    })),
    groups,
    shared_edges: sharedEdges,
  };
}

function snapDrag(payload, placements) {
  const entry = DEVICES.find((item) => item.key === payload.device_id);
  if (!entry) throw new Error(`unknown drag device ${payload.device_id}`);
  const [curX, curY] = placements[entry.key];
  const moving = deviceModel(entry, curX, curY);
  const others = DEVICES.filter((item) => item.key !== entry.key).map((item) =>
    deviceModel(item, placements[item.key][0], placements[item.key][1]),
  );
  return snapDevice(moving, { x: curX, y: curY }, { x: payload.x, y: payload.y }, others);
}

let releaseState;
const stateGate = new Promise((resolve) => {
  releaseState = resolve;
});

// 每个 /api/layout/drag 请求都挂起，等待测试用 fulfill(request, { fail }) 显式放行。
// 与真实单线程 daemon 一致：请求按到达顺序立即被处理（算落点、递增 rev、更新排布），
// 但响应可在网络中乱序送达，由前端按请求序号与 workspace.rev 拒绝过期响应。
const requests = [];
const pendingFulfills = new Map();

function fulfill(request, options = {}) {
  const { fail = false } = options;
  const resolve = pendingFulfills.get(request.id);
  if (!resolve) throw new Error(`request #${request.id} is not pending`);
  pendingFulfills.delete(request.id);
  if (fail) {
    resolve({ status: 400, body: { error: 'operation_failed', message: 'simulated drag failure' } });
    return;
  }
  resolve({ status: 200, body: request.response });
}

const server = http.createServer((req, res) => {
  let body = '';
  req.on('data', (chunk) => {
    body += chunk;
  });
  req.on('end', async () => {
    if (req.url === '/api/state') {
      await stateGate;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(snapshot));
      return;
    }
    if (req.url === '/api/discovery/scan') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ peers: [], firewall_warning: false, probed_interfaces: 1, firewall_guidance: null }));
      return;
    }
    if (req.url === '/api/layout/drag') {
      const payload = JSON.parse(body);
      const result = snapDrag(payload, daemon.placements);
      const nextPlacements = { ...daemon.placements, [payload.device_id]: [result.x, result.y] };
      daemon.placements = nextPlacements;
      daemon.rev += 1;
      const request = {
        id: requests.length + 1,
        url: req.url,
        method: req.method,
        payload,
        result,
        rev: daemon.rev,
        response: buildWorkspace(daemon.rev, nextPlacements),
      };
      requests.push(request);
      const outcome = await new Promise((resolve) => pendingFulfills.set(request.id, resolve));
      res.writeHead(outcome.status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(outcome.body));
      return;
    }
    res.writeHead(404, { 'Content-Type': 'application/json' });
    res.end('{}');
  });
});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
const { port } = server.address();
const realFetch = globalThis.fetch;
globalThis.fetch = (url, init) => {
  const absolute = typeof url === 'string' && url.startsWith('/') ? `http://127.0.0.1:${port}${url}` : url;
  return realFetch(absolute, init);
};

const waitFor = async (predicate, label, timeoutMs = 2000) => {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error(`timed out waiting for ${label}`);
};

const displayedDevice = (canvas, deviceKey) =>
  canvas.devicesWithPositions().find((device) => device.key === deviceKey);

/** 在画布上把设备拖到指定世界原点上（模拟浏览器指针按下 → 移动 → 松手）。 */
function dragDeviceTo(canvas, stage, deviceKey, targetX, targetY, pointerId) {
  canvas.computeView();
  const device = displayedDevice(canvas, deviceKey);
  const screen = device.screens[0];
  const grabWorldX = device.x + screen.x + screen.w / 2;
  const grabWorldY = device.y + screen.y + screen.h / 2;
  const fromX = canvas.toScreenX(grabWorldX);
  const fromY = canvas.toScreenY(grabWorldY);
  const toWorldX = grabWorldX + (targetX - device.x);
  const toWorldY = grabWorldY + (targetY - device.y);
  const toX = canvas.toScreenX(toWorldX);
  const toY = canvas.toScreenY(toWorldY);
  stage.dispatch('pointerdown', { button: 0, pointerId, clientX: fromX, clientY: fromY, preventDefault() {} });
  stage.dispatch('pointermove', { pointerId, clientX: toX, clientY: toY });
  const preview = { rawX: canvas.drag.rawX, rawY: canvas.drag.rawY, previewX: canvas.drag.previewX, previewY: canvas.drag.previewY };
  stage.dispatch('pointerup', { pointerId, clientX: toX, clientY: toY });
  return preview;
}

/** 断言最近一次画布渲染确实用生产 drawSharedEdges 绘制了给定共享边（绿色 4px 线段）。 */
function assertCanvasDrewSharedEdges(canvas, stage, expectedEdges, label) {
  const ctx = stage.getContext();
  const green = '#22c55e';
  const drawnSegments = [];
  for (const stroke of ctx.strokes) {
    if (stroke.strokeStyle !== green || stroke.lineWidth !== 4 || !stroke.segments) continue;
    for (const [x1, y1, x2, y2] of stroke.segments) {
      drawnSegments.push({ x1, y1, x2, y2 });
    }
  }
  // 每条共享边的屏幕端点必须与期望几何换算出的端点完全吻合（浮点误差 1e-6）。
  const close = (a, b) => Math.abs(a - b) < 1e-6;
  for (const edge of expectedEdges) {
    const ex1 = canvas.toScreenX(edge.x1);
    const ey1 = canvas.toScreenY(edge.y1);
    const ex2 = canvas.toScreenX(edge.x2);
    const ey2 = canvas.toScreenY(edge.y2);
    const found = drawnSegments.some(
      (seg) =>
        (close(seg.x1, ex1) && close(seg.y1, ey1) && close(seg.x2, ex2) && close(seg.y2, ey2)) ||
        (close(seg.x1, ex2) && close(seg.y1, ey2) && close(seg.x2, ex1) && close(seg.y2, ey1)),
    );
    assert.ok(found, `${label}: production canvas must draw shared edge ${edge.id}`);
  }
  assert.equal(
    drawnSegments.length,
    expectedEdges.length,
    `${label}: production canvas drew ${drawnSegments.length} shared-edge segments, expected ${expectedEdges.length}`,
  );
}

try {
  // 真实加载 ui/app.js：init() 会初始化 state.canvas 与生产 onDragEnd → handleDragEnd 接线。
  await import('../ui/app.js');
  const { state } = await import('../ui/state.js');
  releaseState();
  await waitFor(() => Boolean(state.snapshot) && state.canvas, 'snapshot load');
  const canvas = state.canvas;
  const stage = getElement('stageCanvas');
  const ctx = stage.getContext();

  // 包裹 state.api.dragDevice 记录每个请求何时被前端消费完毕（resolve/reject 回调已执行），
  // 以便用显式条件等待代替固定 sleep。第 N 次调用对应服务端第 N 个 drag 请求。
  const settled = new Map();
  let dragCallCount = 0;
  const rawDragDevice = state.api.dragDevice.bind(state.api);
  state.api.dragDevice = (deviceId, x, y) => {
    dragCallCount += 1;
    const id = dragCallCount;
    const promise = rawDragDevice(deviceId, x, y);
    settled.set(id, false);
    promise.then(
      () => {
        settled.set(id, true);
      },
      () => {
        settled.set(id, true);
      },
    );
    return promise;
  };
  const waitSettled = (request) => waitFor(() => settled.get(request.id) === true, `drag #${request.id} settled`);
  const waitRequest = (count) => waitFor(() => requests.length === count, `drag request #${count}`);

  canvas.computeView();

  // ---------------------------------------------------------------------------
  // 1) 单次拖拽基线：原始目标请求、乐观预览共享边由生产画布绘制、最终落点与服务端一致。
  // ---------------------------------------------------------------------------
  const baselinePreview = dragDeviceTo(canvas, stage, key(3), 78, 0, 1);
  assert.deepEqual(
    [baselinePreview.previewX, baselinePreview.previewY],
    [100, 70],
    'drag preview snaps to (100,70)',
  );
  assert.deepEqual([baselinePreview.rawX, baselinePreview.rawY], [78, 0], 'raw target is (78,0)');
  await waitRequest(1);
  assert.equal(requests[0].url, '/api/layout/drag');
  assert.equal(requests[0].method, 'POST');
  assert.deepEqual([requests[0].payload.x, requests[0].payload.y], [78, 0], 'request carries raw target (78,0)');
  const displayedWhilePending = displayedDevice(canvas, key(3));
  assert.deepEqual(
    [displayedWhilePending.x, displayedWhilePending.y],
    [100, 70],
    'while awaiting daemon response, canvas must still display the resolved preview (100,70)',
  );
  assert.notEqual(state.pendingDrag, null, 'pending drag preview state must be active during await');
  // 乐观预览的共享边必须由生产 canvas.js 实际绘制出来（而不是测试里另算一遍）。
  const previewEdges = computeSharedEdges(canvas.devicesWithPositions());
  const movingPreviewEdges = previewEdges.filter((edge) => edge.aDevice === key(3) || edge.bDevice === key(3));
  assert.ok(movingPreviewEdges.length >= 2, 'preview shared edges remain visible during await');
  assertCanvasDrewSharedEdges(canvas, stage, previewEdges, 'optimistic preview');

  // 放行基线响应（rev 2）：最终落点 (100,70)，响应内真实 shared_edges 进入 model 并被生产画布绘制。
  ctx.strokes.length = 0;
  fulfill(requests[0]);
  await waitSettled(requests[0]);
  await waitFor(() => state.pendingDrag === null && state.snapshot.workspace.rev === 2, 'baseline drag applied (rev 2)');
  const finalDisplayed = displayedDevice(canvas, key(3));
  assert.deepEqual([finalDisplayed.x, finalDisplayed.y], [100, 70], 'final placement is (100,70)');
  assert.equal(canvas.pendingPosition, null, 'pending preview is cleared after daemon response');
  assert.ok(state.model.sharedEdges.length >= 3, 'daemon response carries real shared_edges');
  assertCanvasDrewSharedEdges(canvas, stage, state.model.sharedEdges, 'after daemon response');

  // ---------------------------------------------------------------------------
  // 2) P1(a) 并发拖拽：req1 先返回、req2 后返回 → req1 的响应绝不能清空 req2 的乐观预览。
  // ---------------------------------------------------------------------------
  dragDeviceTo(canvas, stage, key(3), 400, 360, 2); // req #2：目标 (400,360) 远离其他设备
  await waitRequest(2);
  dragDeviceTo(canvas, stage, key(3), 200, 0, 3); // req #3：目标 (200,0) 贴靠 B 右侧
  await waitRequest(3);
  const reqA1 = requests[1];
  const reqA2 = requests[2];
  assert.deepEqual([reqA1.payload.x, reqA1.payload.y], [400, 360], 'a: req1 raw target');
  assert.deepEqual([reqA2.payload.x, reqA2.payload.y], [200, 0], 'a: req2 raw target');
  assert.notEqual(state.pendingDrag, null, 'a: req2 pendingDrag active');
  const reqA2Preview = { x: state.pendingDrag.x, y: state.pendingDrag.y };
  const reqA2Edges = computeSharedEdges(canvas.devicesWithPositions());
  assert.ok(reqA2Edges.length >= 2, 'a: req2 optimistic preview has shared edges (A-B and B-C)');
  // 先放行旧请求 req1（rev 3）。
  fulfill(reqA1);
  await waitSettled(reqA1);
  assert.notEqual(state.pendingDrag, null, 'a: stale req1 response must NOT clear req2 pendingDrag');
  assert.deepEqual([state.pendingDrag.x, state.pendingDrag.y], [reqA2Preview.x, reqA2Preview.y], 'a: req2 preview preserved');
  assert.equal(state.snapshot.workspace.rev, 2, 'a: stale req1 (rev 3) must not be applied while req2 pending');
  const displayedA = displayedDevice(canvas, key(3));
  assert.deepEqual(
    [displayedA.x, displayedA.y],
    [reqA2Preview.x, reqA2Preview.y],
    'a: canvas still displays req2 optimistic preview after stale req1 response',
  );
  assertCanvasDrewSharedEdges(canvas, stage, reqA2Edges, 'a: req2 preview after stale req1 response');
  // 再放行最新 req2（rev 4）：最终落点 = daemon 对 (200,0) 的结果（贴靠 B 右侧）。
  fulfill(reqA2);
  await waitSettled(reqA2);
  await waitFor(() => state.pendingDrag === null && state.snapshot.workspace.rev === 4, 'a: req2 (rev 4) applied');
  const displayedA2 = displayedDevice(canvas, key(3));
  assert.deepEqual([displayedA2.x, displayedA2.y], [reqA2.result.x, reqA2.result.y], 'a: req2 final placement applied');
  assert.equal(reqA2.rev, 4, 'a: req2 served rev 4');
  assert.equal(state.snapshot.workspace.rev, 4, 'a: workspace rev is 4');
  assert.ok(
    state.model.sharedEdges.some((edge) => edge.aDevice === key(2) && edge.bDevice === key(3)),
    'a: final model has B-C shared edge from daemon response',
  );
  assertCanvasDrewSharedEdges(canvas, stage, state.model.sharedEdges, 'a: final shared edges drawn');

  // ---------------------------------------------------------------------------
  // 3) P1(b) 乱序回退：req2（rev 6）先返回、req1（rev 5）后返回 → 不得回退到 rev 5 的旧排布。
  // ---------------------------------------------------------------------------
  dragDeviceTo(canvas, stage, key(3), 400, 250, 4); // req #4 → rev 5
  await waitRequest(4);
  dragDeviceTo(canvas, stage, key(3), 0, 300, 5); // req #5 → rev 6
  await waitRequest(5);
  const reqB1 = requests[3];
  const reqB2 = requests[4];
  assert.deepEqual([reqB1.payload.x, reqB1.payload.y], [400, 250], 'b: req1 raw target');
  assert.deepEqual([reqB2.payload.x, reqB2.payload.y], [0, 300], 'b: req2 raw target');
  assert.equal(reqB1.rev, 5, 'b: req1 served rev 5');
  assert.equal(reqB2.rev, 6, 'b: req2 served rev 6');
  assert.notDeepEqual(reqB1.result, reqB2.result, 'b: stale response carries a different placement');
  // 先放行较新的 req2（rev 6）。
  fulfill(reqB2);
  await waitSettled(reqB2);
  await waitFor(() => state.pendingDrag === null && state.snapshot.workspace.rev === 6, 'b: req2 (rev 6) applied');
  const displayedB = displayedDevice(canvas, key(3));
  assert.deepEqual([displayedB.x, displayedB.y], [reqB2.result.x, reqB2.result.y], 'b: req2 final placement applied');
  const revAfterB2 = state.snapshot.workspace.rev;
  const modelAfterB2 = state.model;
  // 再放行旧的 req1（rev 5）：必须被拒绝，不得回退到 rev 5 或覆盖 req2 的排布/预览。
  fulfill(reqB1);
  await waitSettled(reqB1);
  assert.equal(state.snapshot.workspace.rev, revAfterB2, 'b: stale rev 5 must not regress workspace rev');
  assert.equal(state.model, modelAfterB2, 'b: stale rev 5 must not rebuild model');
  const displayedBAfter = displayedDevice(canvas, key(3));
  assert.deepEqual(
    [displayedBAfter.x, displayedBAfter.y],
    [reqB2.result.x, reqB2.result.y],
    'b: displayed placement stays at req2 result after stale rev 5',
  );
  assert.equal(state.pendingDrag, null, 'b: pendingDrag stays cleared after stale response');

  // ---------------------------------------------------------------------------
  // 4) P1(c) 旧请求失败不清新预览：req1 失败、req2 仍 pending → req2 预览必须保留。
  // ---------------------------------------------------------------------------
  dragDeviceTo(canvas, stage, key(3), 400, 500, 6); // req #6 → 将失败
  await waitRequest(6);
  dragDeviceTo(canvas, stage, key(3), 200, 500, 7); // req #7 → 最新、仍挂起
  await waitRequest(7);
  const reqC1 = requests[5];
  const reqC2 = requests[6];
  assert.deepEqual([reqC2.payload.x, reqC2.payload.y], [200, 500], 'c: req2 raw target');
  assert.notEqual(state.pendingDrag, null, 'c: req2 pendingDrag active');
  const reqC2Preview = { x: state.pendingDrag.x, y: state.pendingDrag.y };
  // 放行 req1 失败。
  fulfill(reqC1, { fail: true });
  await waitSettled(reqC1);
  assert.notEqual(state.pendingDrag, null, 'c: failed stale req1 must NOT clear req2 pendingDrag');
  assert.deepEqual([state.pendingDrag.x, state.pendingDrag.y], [reqC2Preview.x, reqC2Preview.y], 'c: req2 preview preserved');
  assert.equal(state.snapshot.workspace.rev, 6, 'c: stale failure must not touch workspace snapshot');
  const displayedC = displayedDevice(canvas, key(3));
  assert.deepEqual(
    [displayedC.x, displayedC.y],
    [reqC2Preview.x, reqC2Preview.y],
    'c: canvas still displays req2 optimistic preview after stale req1 failure',
  );
  // 最后放行 req2（最新的 rev 8）：最终落点 = daemon 对 (200,500) 的结果。
  fulfill(reqC2);
  await waitSettled(reqC2);
  await waitFor(() => state.pendingDrag === null && state.snapshot.workspace.rev === reqC2.rev, 'c: req2 applied');
  const displayedC2 = displayedDevice(canvas, key(3));
  assert.deepEqual([displayedC2.x, displayedC2.y], [reqC2.result.x, reqC2.result.y], 'c: req2 final placement applied');
  assert.equal(canvas.pendingPosition, null, 'c: pending preview is cleared after latest daemon response');

  // ---------------------------------------------------------------------------
  // 5) P1(d) workspace.revision 守卫：拖拽在途期间若已收到更高版本快照（如 SSE 推送），
  //    该拖拽返回的旧 rev 响应必须被拒绝，不得覆盖更新的快照。
  // ---------------------------------------------------------------------------
  const modelBeforeD = state.model;
  dragDeviceTo(canvas, stage, key(3), 50, 50, 8); // req #8：较旧响应
  await waitRequest(8);
  const reqD = requests[7];
  assert.ok(reqD.rev < 100, 'd: drag response rev is lower than the newer snapshot rev 100');
  const newerSnapshot = JSON.parse(JSON.stringify(snapshot));
  newerSnapshot.workspace.rev = 100;
  newerSnapshot.workspace.placements = [
    { device_id: key(1), x: 0, y: 0 },
    { device_id: key(2), x: 100, y: -30 },
    { device_id: key(3), x: 0, y: 300 },
  ];
  state.actions.applySnapshot(newerSnapshot);
  assert.equal(state.snapshot.workspace.rev, 100, 'd: newer snapshot rev 100 applied');
  assert.notEqual(state.pendingDrag, null, 'd: pendingDrag remains active across snapshot update');
  assert.notEqual(state.model, modelBeforeD, 'd: newer snapshot rebuilt model');
  const modelAfterNewer = state.model;
  // 放行在途拖拽（其 rev 远小于 100）：必须被 revision 守卫拒绝。
  fulfill(reqD);
  await waitSettled(reqD);
  await waitFor(() => state.pendingDrag === null, 'd: pendingDrag cleared after stale drag returns');
  assert.equal(state.snapshot.workspace.rev, 100, 'd: lower-rev drag response must not overwrite rev 100');
  assert.equal(state.model, modelAfterNewer, 'd: lower-rev drag response must not rebuild model');
  const displayedD = displayedDevice(canvas, key(3));
  assert.deepEqual([displayedD.x, displayedD.y], [0, 300], 'd: displayed placement stays at rev 100 snapshot');
  assert.equal(canvas.pendingPosition, null, 'd: pending preview cleared once drag settles');

  console.log('app drag wiring OK');
} finally {
  globalThis.fetch = realFetch;
  server.close();
}

// 关闭 app 启动时注册的轮询定时器并显式退出。
process.exit(0);
