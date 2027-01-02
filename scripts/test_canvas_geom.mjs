// EdgeKVM 控制界面几何黄金夹具与真实模块行为校验（Node 原生 ES 模块，零构建、零 npm install）。
//
// 直接 import ui/canvas_geom.js 与 crates/kvm-layout/tests/fixtures/canvas_geom_golden.json，
// 断言共享边、拖拽磁吸落点与悬空/推开结果与 Rust `kvm-layout` 单测逐字段一致；
// 并加载 ui/api.js、ui/modals.js 等真实 ES 模块，在最小 DOM 桩上校验安全与状态行为。

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  GEOM_CONFIG,
  computeInternalSeams,
  computeSharedEdges,
  resolveOverlapPosition,
  snapDevice,
  snapPreview,
  worldScreens,
} from '../ui/canvas_geom.js';
import { deviceIdHex, shortDeviceId } from '../ui/api.js';
import { parseHtmlById } from './html_fixture.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..');
const fixturePath = path.join(root, 'crates/kvm-layout/tests/fixtures/canvas_geom_golden.json');
const fixture = JSON.parse(fs.readFileSync(fixturePath, 'utf8'));

function deviceKeyOf(scenario, number) {
  const prefix = String(number).padStart(2, '0').repeat(32);
  const device = scenario.devices.find((item) => item.key === prefix);
  assert.ok(device, `scenario ${scenario.name} is missing device ${number}`);
  return device.key;
}

function stripId(edge) {
  const { id: _id, axis: _axis, ...rest } = edge;
  return rest;
}

function assertSharedEdges(actual, expected, label) {
  assert.equal(actual.length, expected.length, `${label}: shared edge count`);
  for (let i = 0; i < expected.length; i += 1) {
    assert.deepEqual(stripId(actual[i]), stripId(expected[i]), `${label}: edge[${i}]`);
    assert.equal(actual[i].id, expected[i].id, `${label}: edge[${i}] id`);
  }
}

/** 轻量 JS 词法分析器：跳过注释与模板文本，但保留模板插值 ${...} 内可执行代码，
 *  并保留字符串字面量的实际内容（用于方括号属性访问的 sink 检查）。 */
function tokenizeJs(src) {
  const tokens = [];
  let i = 0;
  const n = src.length;
  const templateStack = [];
  const isIdentStart = (c) => /[A-Za-z_$]/.test(c);
  const isIdentPart = (c) => /[A-Za-z0-9_$]/.test(c);
  const readQuoted = (quote) => {
    let value = '';
    i += 1;
    while (i < n && src[i] !== quote) {
      if (src[i] === '\\' && i + 1 < n) {
        value += src[i + 1];
        i += 2;
      } else {
        value += src[i];
        i += 1;
      }
    }
    if (i < n) i += 1;
    return value;
  };
  while (i < n) {
    const c = src[i];
    if (c === ' ' || c === '\t' || c === '\n' || c === '\r') {
      i += 1;
      continue;
    }
    if (c === '/' && src[i + 1] === '/') {
      i += 2;
      while (i < n && src[i] !== '\n') i += 1;
      continue;
    }
    if (c === '/' && src[i + 1] === '*') {
      i += 2;
      while (i + 1 < n && !(src[i] === '*' && src[i + 1] === '/')) i += 1;
      i += 2;
      continue;
    }
    if (c === "'" || c === '"') {
      const value = readQuoted(c);
      tokens.push({ type: 'string', value });
      continue;
    }
    if (c === '`') {
      i += 1;
      let chunk = '';
      let sawInterpolation = false;
      while (i < n && src[i] !== '`') {
        if (src[i] === '\\' && i + 1 < n) {
          chunk += src[i + 1];
          i += 2;
          continue;
        }
        if (src[i] === '$' && src[i + 1] === '{') {
          i += 2;
          templateStack.push(0);
          sawInterpolation = true;
          break;
        }
        chunk += src[i];
        i += 1;
      }
      if (!sawInterpolation) {
        if (i < n && src[i] === '`') i += 1;
        tokens.push({ type: 'string', value: chunk });
      }
      continue;
    }
    if (templateStack.length && c === '}') {
      if (templateStack[templateStack.length - 1] === 0) {
        templateStack.pop();
        i += 1;
        let chunk = '';
        let sawInterpolation = false;
        while (i < n && src[i] !== '`') {
          if (src[i] === '\\' && i + 1 < n) {
            chunk += src[i + 1];
            i += 2;
            continue;
          }
          if (src[i] === '$' && src[i + 1] === '{') {
            i += 2;
            templateStack.push(0);
            sawInterpolation = true;
            break;
          }
          chunk += src[i];
          i += 1;
        }
        if (!sawInterpolation) {
          if (i < n && src[i] === '`') i += 1;
          tokens.push({ type: 'string', value: chunk });
        }
        continue;
      }
      templateStack[templateStack.length - 1] -= 1;
      i += 1;
      tokens.push({ type: 'punct', value: '}' });
      continue;
    }
    if (templateStack.length && c === '{') {
      templateStack[templateStack.length - 1] += 1;
      i += 1;
      tokens.push({ type: 'punct', value: '{' });
      continue;
    }
    if (isIdentStart(c)) {
      let j = i + 1;
      while (j < n && isIdentPart(src[j])) j += 1;
      tokens.push({ type: 'ident', value: src.slice(i, j) });
      i = j;
      continue;
    }
    if (/[0-9]/.test(c)) {
      let j = i + 1;
      while (j < n && /[0-9a-fA-FxX._]/.test(src[j])) j += 1;
      tokens.push({ type: 'number', value: src.slice(i, j) });
      i = j;
      continue;
    }
    tokens.push({ type: 'punct', value: c });
    i += 1;
  }
  return tokens;
}

function assertSnapResult(actual, expected, label) {
  assert.equal(actual.x, expected.x, `${label}: x`);
  assert.equal(actual.y, expected.y, `${label}: y`);
  assert.equal(actual.snapped, expected.snapped, `${label}: snapped`);
  assert.equal(actual.detached, expected.detached, `${label}: detached`);
  assert.equal(actual.rejected, expected.rejected, `${label}: rejected`);
  assert.equal(actual.resolved, expected.resolved, `${label}: resolved`);
}

// 1) 黄金夹具：共享边 + 拖拽落点 + 共享边列表。
// 默认配置场景不注入阈值（直接走 GEOM_CONFIG 生产默认），避免测试覆盖掩盖默认值漂移。
function scenarioConfig(scenario) {
  return scenario.usesDefaults ? GEOM_CONFIG : scenario.config;
}

for (const scenario of fixture.scenarios) {
  const config = scenarioConfig(scenario);
  let placedDevices = scenario.devices;
  let movingKey = null;
  if (scenario.snap) {
    movingKey = scenario.snap.deviceKey;
    assert.ok(
      scenario.devices.some((device) => device.key === movingKey),
      `${scenario.name}: snap.deviceKey must match a device`,
    );
    placedDevices = scenario.devices.map((device) =>
      device.key === movingKey
        ? { ...device, x: scenario.expectedSnap.x, y: scenario.expectedSnap.y }
        : device,
    );
  }
  const edges = computeSharedEdges(placedDevices, config);
  assertSharedEdges(edges, scenario.expectedSharedEdges, scenario.name);

  if (!scenario.snap) continue;
  const moving = scenario.devices.find((device) => device.key === movingKey);
  const others = scenario.devices.filter((device) => device.key !== movingKey);
  const current = { x: scenario.snap.current[0], y: scenario.snap.current[1] };
  const target = { x: scenario.snap.target[0], y: scenario.snap.target[1] };
  const result = snapDevice(moving, current, target, others, config);
  assertSnapResult(result, scenario.expectedSnap, scenario.name);
  // 移动设备共享边单独断言，避免与工作区全部共享边混淆。
  assertSharedEdges(result.sharedEdges, scenario.expectedMovingSharedEdges, `${scenario.name} moving edges`);

  // 画布拖拽预览 snapPreview 与 snapDevice 落点必须一致。
  const preview = snapPreview(moving, target.x, target.y, others, config);
  assert.equal(preview.x, result.x, `${scenario.name}: snapPreview x`);
  assert.equal(preview.y, result.y, `${scenario.name}: snapPreview y`);
}

// 2) 生产默认阈值对象直接与共享夹具 defaults 对比（逐项锁死，不靠场景输出间接推导）。
assert.ok(fixture.defaults, 'fixture must declare defaults');
assert.deepEqual(
  {
    min_overlap: GEOM_CONFIG.minOverlap,
    snap_distance: GEOM_CONFIG.snapDistance,
    corner_snap_limit: GEOM_CONFIG.cornerSnapLimit,
    touch_eps: GEOM_CONFIG.touchEps,
    inward_offset: GEOM_CONFIG.inwardOffset,
  },
  fixture.defaults,
  'GEOM_CONFIG production defaults must equal fixture.defaults',
);

// 3) 本机屏组内接缝绝不生成共享边，且虚线接缝仍可绘制。
{
  const group = {
    key: '01'.repeat(32),
    online: true,
    x: 0,
    y: 0,
    screens: [
      { id: 'left', x: 0, y: 0, w: 100, h: 100 },
      { id: 'right', x: 100, y: 0, w: 100, h: 100 },
    ],
  };
  assert.equal(computeSharedEdges([group]).length, 0);
  assert.equal(computeInternalSeams(worldScreens(group)).length, 1);
  assert.equal(worldScreens(group)[1].x, 100);
}

// 4) 重叠推开与离线占位：离线设备阻挡拖拽但不贡献共享边。
{
  const moving = {
    key: '02'.repeat(32),
    online: true,
    x: 0,
    y: 0,
    screens: [{ id: 'b', x: 0, y: 0, w: 100, h: 100 }],
  };
  const open = { key: '01'.repeat(32), online: true, x: 0, y: 0, screens: [{ id: 'a', x: 0, y: 0, w: 200, h: 100 }] };
  const offline = {
    key: '03'.repeat(32),
    online: false,
    x: 400,
    y: 0,
    screens: [{ id: 'c', x: 0, y: 0, w: 100, h: 100 }],
  };
  const pushed = resolveOverlapPosition(moving, 50, 10, [open]);
  assert.deepEqual([pushed.x, pushed.y, pushed.stillOverlap], [50, 100, false]);
  // 挡住离线占位所在区域：被推离后不得与离线占位正面积重叠。
  const blocked = snapDevice(moving, { x: 0, y: 0 }, { x: 480, y: 27 }, [open, offline]);
  const blockedRects = worldScreens({ ...moving, x: blocked.x, y: blocked.y });
  const offlineRects = worldScreens(offline);
  for (const rect of blockedRects) {
    for (const obstacle of offlineRects) {
      assert.ok(
        rect.x + rect.w <= obstacle.x ||
          obstacle.x + obstacle.w <= rect.x ||
          rect.y + rect.h <= obstacle.y ||
          obstacle.y + obstacle.h <= rect.y,
        'drag result must not overlap offline placeholder',
      );
    }
  }
  // 离线设备不贡献共享边。
  const offlineOnly = snapDevice(moving, { x: 0, y: 0 }, { x: 100, y: 0 }, [offline]);
  assert.equal(offlineOnly.sharedEdges.length, 0);
}

// 5) 真实模块行为：api.js 设备标识规整与短标识。
assert.equal(deviceIdHex([1, 2, 255]), '0102ff');
assert.equal(deviceIdHex('AB:CD:01'), 'abcd01');
assert.equal(shortDeviceId('0102030405060708090a0b0c0d0e0f10'), '010203040506…');

// 7) 真实模块行为：WorkspaceCanvas 指针拖动 → 预览 → 提交（原始目标）→ HTTP 返回一致。
{
  // 最小 DOM 桩：仅实现 canvas.js 构造与事件所需接口。
  class CanvasStub {
    constructor(width, height) {
      this.width = 0;
      this.height = 0;
      this.clientWidth = width;
      this.clientHeight = height;
      this.listeners = {};
      this.classList = {
        set: new Set(),
        add(name) { this.set.add(name); },
        remove(name) { this.set.delete(name); },
        toggle(name, force) { if (force === undefined) force = !this.set.has(name); if (force) this.set.add(name); else this.set.delete(name); },
        contains(name) { return this.set.has(name); },
      };
      this.ctx = {
        measureText: () => ({ width: 10 }),
        setTransform() {},
        fillRect() {},
        strokeRect() {},
        fillText() {},
        beginPath() {},
        moveTo() {},
        lineTo() {},
        stroke() {},
        arc() {},
        fill() {},
        save() {},
        restore() {},
        rect() {},
        clip() {},
        setLineDash() {},
      };
    }
    addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
    getBoundingClientRect() { return { width: this.clientWidth, height: this.clientHeight, left: 0, top: 0 }; }
    getContext() { return this.ctx; }
    setPointerCapture() {}
    releasePointerCapture() {}
  }
  const canvasEl = new CanvasStub(1920, 1080);
  globalThis.window = globalThis.window || {};
  globalThis.window.addEventListener = globalThis.window.addEventListener || (() => {});
  globalThis.window.devicePixelRatio = 1;
  const { WorkspaceCanvas } = await import('../ui/canvas.js');
  const key = (n) => String(n).padStart(2, '0').repeat(32);
  const devices = [
    { key: key(1), isLocal: false, displayName: 'A', online: true, x: 0, y: 0, screens: [{ id: 'a', x: 0, y: 0, w: 100, h: 100 }] },
    { key: key(2), isLocal: false, displayName: 'B', online: true, x: 100, y: -30, screens: [{ id: 'b', x: 0, y: 0, w: 100, h: 100 }] },
    { key: key(3), isLocal: true, displayName: 'C', online: true, x: 300, y: 300, screens: [{ id: 'm', x: 0, y: 0, w: 100, h: 100 }] },
  ];
  const submitted = [];
  const canvas = new WorkspaceCanvas(canvasEl, {
    onStatus() {},
    onDragEnd(deviceKey, rawX, rawY, previewX, previewY) {
      submitted.push({ deviceKey, rawX, rawY, previewX, previewY });
    },
  });
  canvas.setModel({ devices, sharedEdges: [], routing: {} });
  canvas.resize();
  canvas.computeView();
  // 计算目标世界坐标 (78,78) 对应的屏幕 client 坐标。
  const clientOf = (wx, wy) => ({ x: canvas.toScreenX(wx), y: canvas.toScreenY(wy) });
  const start = clientOf(350, 350); // C 的中心附近
  const to = clientOf(78 + 50, 78 + 50); // 移动后 C 中心移到 (78+50, 78+50)
  const pointerId = 1;
  canvas.onPointerDown({ button: 0, pointerId, clientX: start.x, clientY: start.y, preventDefault() {} });
  canvas.onPointerMove({ pointerId, clientX: to.x, clientY: to.y });
  const preview = { x: canvas.drag.previewX, y: canvas.drag.previewY };
  canvas.onPointerEnd({ pointerId, clientX: to.x, clientY: to.y });
  assert.equal(submitted.length, 1, 'canvas must submit exactly one drag on pointer up');
  const sub = submitted[0];
  assert.equal(sub.deviceKey, key(3), 'submitted device key');
  // 提交的必须是原始目标（夹紧后整数），而非已解析的预览坐标。
  assert.ok(Number.isInteger(sub.rawX) && Number.isInteger(sub.rawY), 'raw target must be integer');
  assert.equal(preview.x, 100, 'preview snaps to (100,78)');
  assert.equal(preview.y, 78, 'preview snaps to (100,78)');
  // 用提交的原始目标再次调用后台等价解析（snapDevice 模拟 daemon），应与预览一致。
  const moving = devices[2];
  const others = [devices[0], devices[1]];
  const daemon = snapDevice(moving, { x: sub.rawX, y: sub.rawY }, { x: sub.rawX, y: sub.rawY }, others);
  assert.equal(daemon.x, preview.x, 'daemon result must equal preview x');
  assert.equal(daemon.y, preview.y, 'daemon result must equal preview y');
  // 原始目标必须等于 (78,78) 这类未吸附坐标。
  assert.deepEqual([sub.rawX, sub.rawY], [78, 78], 'raw target must be the un-snapped clamped target');
}

// 7b) 视口边缘拖动：夹紧必须落在整数边界（i32 请求字段），不得把小数坐标交给后台引擎。
{
  class CanvasStub {
    constructor(width, height) {
      this.width = 0;
      this.height = 0;
      this.clientWidth = width;
      this.clientHeight = height;
      this.listeners = {};
      const set = new Set();
      this.classList = {
        add(name) { set.add(name); },
        remove(name) { set.delete(name); },
        toggle(name, force) { if (force === undefined) force = !set.has(name); if (force) set.add(name); else set.delete(name); },
        contains(name) { return set.has(name); },
      };
      this.ctx = {
        measureText: () => ({ width: 10 }),
        setTransform() {}, fillRect() {}, strokeRect() {}, fillText() {}, beginPath() {}, moveTo() {},
        lineTo() {}, stroke() {}, arc() {}, fill() {}, save() {}, restore() {}, rect() {}, clip() {}, setLineDash() {},
      };
    }
    addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
    getBoundingClientRect() { return { width: this.clientWidth, height: this.clientHeight, left: 0, top: 0 }; }
    getContext() { return this.ctx; }
    setPointerCapture() {}
    releasePointerCapture() {}
  }
  globalThis.window = globalThis.window || {};
  globalThis.window.addEventListener = globalThis.window.addEventListener || (() => {});
  globalThis.window.devicePixelRatio = 1;
  const { WorkspaceCanvas } = await import('../ui/canvas.js');
  const key = (n) => String(n).padStart(2, '0').repeat(32);
  const wide = { key: key(1), isLocal: true, displayName: 'Wide', online: true, x: 0, y: 0, screens: [{ id: 'w', x: 0, y: 0, w: 1921, h: 1080 }] };
  const submitted = [];
  const canvasEl = new CanvasStub(800, 600);
  const canvas = new WorkspaceCanvas(canvasEl, {
    onStatus() {},
    onDragEnd(deviceKey, rawX, rawY, previewX, previewY) { submitted.push({ deviceKey, rawX, rawY, previewX, previewY }); },
  });
  canvas.setModel({ devices: [wide], sharedEdges: [], routing: {} });
  canvas.resize();
  canvas.computeView();
  const minOriginX = Math.ceil(Math.ceil(canvas.view.x + 18) - 0);
  const maxOriginX = Math.floor(Math.floor(canvas.view.x + canvas.view.w - 18) - 1921);
  // 拖动指针到视口左下角（产生远小于 minOriginX 的原始目标）后松手。
  canvas.onPointerDown({ button: 0, pointerId: 5, clientX: 400, clientY: 300, preventDefault() {} });
  canvas.onPointerMove({ pointerId: 5, clientX: -100000, clientY: -100000 });
  canvas.onPointerEnd({ pointerId: 5, clientX: -100000, clientY: -100000 });
  assert.equal(submitted.length, 1, 'viewport-edge drag must submit once');
  const sub = submitted[0];
  assert.ok(Number.isInteger(sub.rawX) && Number.isInteger(sub.rawY), 'edge drag raw target must be integer');
  assert.equal(sub.rawX, minOriginX, 'x clamps to the integer min bound');
  assert.ok(Number.isInteger(sub.previewX) && Number.isInteger(sub.previewY), 'preview must stay integer');
  // 反向拖动到视口右上角也必须是整数边界。
  submitted.length = 0;
  canvas.onPointerDown({ button: 0, pointerId: 6, clientX: 400, clientY: 300, preventDefault() {} });
  canvas.onPointerMove({ pointerId: 6, clientX: 100000, clientY: 100000 });
  canvas.onPointerEnd({ pointerId: 6, clientX: 100000, clientY: 100000 });
  assert.equal(submitted.length, 1);
  assert.ok(Number.isInteger(submitted[0].rawX) && Number.isInteger(submitted[0].rawY));
  assert.equal(submitted[0].rawX, maxOriginX, 'x clamps to the integer max bound');
}

// 7c) 生产接线回归（独立子进程运行 scripts/test_canvas_geom_app.mjs）：
// 真实加载 ui/app.js（含 init() 与 onDragEnd → handleDragEnd 接线）与本地回环 HTTP server，
// 挂起拖拽响应，断言响应前仍显示已解析预览（100,78）、请求体是原始目标（78,78），
// 再显式放行响应验证最终落点。独立子进程避免 ui/app.js 的 init() 污染当前进程模块缓存。
{
  const { spawnSync } = await import('node:child_process');
  const appTestPath = path.join(here, 'test_canvas_geom_app.mjs');
  const child = spawnSync(process.execPath, [appTestPath], { encoding: 'utf8', timeout: 30000 });
  if (child.status !== 0) {
    throw new Error(
      `app drag wiring test failed (status=${child.status}):\n${child.stdout}\n${child.stderr}`,
    );
  }
  assert.match(child.stdout, /app drag wiring OK/, 'app drag wiring child script must report success');
}


// 8) 真实模块行为：配对码弹窗默认焦点在「拒绝」，回车在两种焦点下都阻止默认激活且永不提交接受。
{
  class FakeElement {
    constructor(spec = {}) {
      this.id = spec.id || '';
      this.tagName = (spec.tag || 'div').toUpperCase();
      this.textContent = '';
      this.className = spec.class || '';
      this.disabled = false;
      this.value = '';
      this.listeners = {};
      const set = new Set((spec.class || '').split(/\s+/).filter(Boolean));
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
    focus() {
      globalThis.document.activeElement = this;
    }
    append() {}
    setAttribute() {}
    getAttribute() {
      return null;
    }
    replaceChildren() {}
    getBoundingClientRect() {
      return { width: 640, height: 420, left: 0, top: 0 };
    }
    getContext() {
      return {
        measureText: () => ({ width: 10 }),
        setTransform() {},
        fillRect() {},
        strokeRect() {},
        fillText() {},
        beginPath() {},
        moveTo() {},
        lineTo() {},
        stroke() {},
        arc() {},
        fill() {},
        save() {},
        restore() {},
        rect() {},
        clip() {},
        setLineDash() {},
      };
    }
  }

  const html = fs.readFileSync(path.join(root, 'ui/index.html'), 'utf8');
  const byId = parseHtmlById(html);
  // 真实解析 HTML：配对弹窗控件必须存在、是 button 且 type=button（防止表单内默认提交），拒绝先于确认。
  const reject = byId.get('pairingReject');
  const accept = byId.get('pairingAccept');
  assert.ok(reject, 'ui/index.html must declare a pairingReject element');
  assert.ok(accept, 'ui/index.html must declare a pairingAccept element');
  assert.equal(reject.tag, 'button', 'pairingReject must be a <button>');
  assert.equal(accept.tag, 'button', 'pairingAccept must be a <button>');
  assert.equal(reject.attrs.type, 'button', 'pairingReject must be type=button');
  assert.equal(accept.attrs.type, 'button', 'pairingAccept must be type=button');
  assert.ok(reject.index < accept.index, '「拒绝」 must precede 「确认配对」 in parsed document order');

  // 只根据真实解析出的 HTML 元素构建 DOM（不捏造缺失控件，缺控件即刻失败）。
  const elements = new Map();
  for (const spec of byId.values()) {
    elements.set(spec.id, new FakeElement({ id: spec.id, tag: spec.tag, class: spec.class }));
  }
  const getElement = (id) => {
    if (!elements.has(id)) throw new Error(`ui/index.html missing element #${id}`);
    return elements.get(id);
  };
  const documentListeners = {};
  globalThis.document = {
    activeElement: null,
    getElementById: (id) => elements.get(id) || null,
    createElement: (tag) => new FakeElement({ tag }),
    addEventListener: (type, fn) => {
      (documentListeners[type] ||= []).push(fn);
    },
  };
  globalThis.window = {
    location: { hash: '', pathname: '/', search: '' },
    history: { replaceState() {} },
    sessionStorage: {
      store: {},
      getItem(key) {
        return this.store[key] || '';
      },
      setItem(key, value) {
        this.store[key] = value;
      },
      removeItem(key) {
        delete this.store[key];
      },
    },
    addEventListener() {},
    devicePixelRatio: 1,
    confirm: () => true,
  };
  globalThis.ResizeObserver = class {
    observe() {}
  };

  const { cacheDom, state } = await import('../ui/state.js');
  cacheDom();
  const modals = await import('../ui/modals.js');
  const calls = [];
  state.api = {
    respondPairing: async (sessionId, accept) => {
      calls.push({ sessionId, accept });
      return {
        session_id: sessionId,
        code: '123456',
        role: 'Initiator',
        peer_name: 'Peer',
        peer_device_id_hex: 'aa'.repeat(32),
      };
    },
  };
  state.actions = {
    handleActionResult() {},
    handleError() {},
    refreshState() {},
    startWithToken() {},
  };
  state.pendingPairings = [];
  state.answeredPairings = new Set();
  state.activePairingSessionId = null;
  modals.bindModalUi();
  modals.syncPendingFromSnapshot({
    pending_pairings: [{ session_id: 7, role: 'Initiator', peer_name: 'Peer', code: '123456' }],
  });
  assert.equal(state.pendingPairings.length, 1);
  modals.renderPairingModal();
  assert.equal(getElement('pairingModal').classList.contains('hidden'), false, 'pairing modal must open');
  assert.equal(
    globalThis.document.activeElement,
    getElement('pairingReject'),
    'default focus must land on 「拒绝」',
  );

  const pressEnter = () => {
    let prevented = false;
    let stopped = false;
    for (const handler of documentListeners.keydown || []) {
      handler({
        key: 'Enter',
        preventDefault: () => {
          prevented = true;
        },
        stopPropagation: () => {
          stopped = true;
        },
      });
    }
    return { prevented, stopped };
  };

  // 情况 A：焦点在「拒绝」按钮上按回车 → 阻止默认激活（防止浏览器触发按钮 click）+ 只拒绝。
  const keyA = pressEnter();
  assert.equal(keyA.prevented, true, 'Enter on 「拒绝」 must suppress default activation');
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(calls.length, 1, 'Enter on 「拒绝」 must trigger exactly one response');
  assert.equal(calls[0].accept, false, 'Enter on 「拒绝」 must reject, not accept');

  // 情况 B：焦点在确认按钮时按回车 → 同样必须阻止默认激活（否则浏览器会 click 接受），
  // 且不得提交接受，并把焦点拉回「拒绝」。
  calls.length = 0;
  getElement('pairingModal').classList.remove('hidden');
  state.pendingPairings = [{ session_id: 8, role: 'Initiator', peer_name: 'Peer2', code: '654321' }];
  state.activePairingSessionId = 8;
  modals.renderPairingModal();
  getElement('pairingAccept').focus();
  const keyB = pressEnter();
  assert.equal(keyB.prevented, true, 'Enter while 「确认配对」 focused must suppress default activation');
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(calls.length, 0, 'Enter while 「确认配对」 focused must NOT submit acceptance');
  assert.ok(
    !calls.some((call) => call.accept === true),
    'no Enter path may ever submit accept=true',
  );
  assert.equal(globalThis.document.activeElement, getElement('pairingReject'), 'focus is pulled back to 「拒绝」');
  assert.equal(state.pendingPairings[0].session_id, 8, 'pairing request remains pending');
  state.api = null;
}


// 9) 语法感知的 DOM/脚本注入点检查：用 JS 词法分析器（保留模板插值内可执行代码、
//    保留字符串字面量实际内容）扫描 ui/*.js 的标识符/成员访问点，同时覆盖点访问与方括号访问。
//    - 危险 HTML sink：innerHTML / outerHTML / insertAdjacentHTML / document.write / document.writeln
//    - 危险脚本执行：eval(...) / new Function(...) / Function(...) / globalThis['eval'] 等
{
  const uiDir = path.join(root, 'ui');
  const files = fs.readdirSync(uiDir).filter((name) => name.endsWith('.js')).sort();
  assert.ok(files.length > 0, 'ui/ must contain JS modules');
  const htmlSinks = new Set(['innerHTML', 'outerHTML', 'insertAdjacentHTML']);
  const docSinks = new Set(['write', 'writeln']);
  for (const name of files) {
    const src = fs.readFileSync(path.join(uiDir, name), 'utf8');
    const tokens = tokenizeJs(src);
    for (let i = 0; i < tokens.length; i += 1) {
      const tok = tokens[i];
      if (tok.type === 'ident') {
        if (htmlSinks.has(tok.value)) {
          assert.fail(`forbidden DOM HTML sink '${tok.value}' found in ui/${name}`);
        }
        if (tok.value === 'eval') {
          assert.fail(`forbidden dynamic script sink 'eval' found in ui/${name}`);
        }
        if (
          tok.value === 'Function' &&
          i > 0 &&
          tokens[i - 1].type === 'ident' &&
          tokens[i - 1].value === 'new'
        ) {
          assert.fail(`forbidden dynamic script sink 'new Function' found in ui/${name}`);
        }
      }
      // 点访问：document.write / document.writeln / obj.innerHTML / window.Function / globalThis.eval
      if (tok.type === 'ident' && tokens[i + 1]?.value === '.') {
        const member = tokens[i + 2];
        if (member?.type === 'ident' && htmlSinks.has(member.value)) {
          assert.fail(`forbidden DOM HTML sink '${tok.value}.${member.value}' found in ui/${name}`);
        }
        if (tok.value === 'document' && member?.type === 'ident' && docSinks.has(member.value)) {
          assert.fail(`forbidden document.${member.value} sink found in ui/${name}`);
        }
        if (member?.type === 'ident' && member.value === 'eval') {
          assert.fail(`forbidden dynamic script sink '${tok.value}.eval' found in ui/${name}`);
        }
        if (member?.type === 'ident' && member.value === 'Function') {
          assert.fail(`forbidden dynamic script sink '${tok.value}.Function' found in ui/${name}`);
        }
      }
      // 方括号访问（字符串字面量）：el['innerHTML'] / document['write'] / window['Function'] /
      // globalThis['eval'] / e["insertAdjacentHTML"] 等。
      if (tokens[i + 1]?.value === '[' && tokens[i + 2]?.type === 'string' && tokens[i + 3]?.value === ']') {
        // 跳过上一 token 也是标识符的数字索引形式；这里只关心属性名按键。
        const key = tokens[i + 2].value;
        if (htmlSinks.has(key)) {
          assert.fail(`forbidden DOM HTML sink '${key}' (bracket access) found in ui/${name}`);
        }
        if (tok.type === 'ident' && tok.value === 'document' && docSinks.has(key)) {
          assert.fail(`forbidden document['${key}'] sink found in ui/${name}`);
        }
        if (key === 'eval') {
          assert.fail(`forbidden dynamic script sink 'eval' (bracket access) found in ui/${name}`);
        }
        if (key === 'Function') {
          assert.fail(`forbidden dynamic script sink 'Function' (bracket access) found in ui/${name}`);
        }
      }
    }
  }
  // 行为覆盖：外部文本经 createEl 渲染时写入 textContent（DOM 文本节点），不触发 HTML 解析。
  const { createEl } = await import('../ui/state.js');
  let innerHtmlAssigned = false;
  const fakeEl = {
    className: '',
    _text: '',
    set textContent(v) {
      this._text = String(v);
    },
    get textContent() {
      return this._text;
    },
    set innerHTML(_v) {
      innerHtmlAssigned = true;
    },
  };
  const realDoc = globalThis.document;
  globalThis.document = { createElement: () => fakeEl };
  try {
    const payload = '<img src=x onerror="alert(1)">外部文本';
    const el = createEl('span', 'x', payload);
    assert.equal(el.textContent, payload, 'external text must be rendered via textContent');
    assert.equal(innerHtmlAssigned, false, 'external text must never go through innerHTML');
  } finally {
    globalThis.document = realDoc;
  }
}

// 9b) 生产渲染路径行为覆盖：直接调用 ui/panels.js 与 ui/modals.js 的渲染函数，
//     输入含 `<img src=x onerror=alert(1)>` 的设备名 / 错误提示，断言全部走 textContent 且零 innerHTML 写入。
{
  let innerHtmlAssigned = false;
  const sinkLog = [];
  class RecordingElement {
    constructor(tag = 'div', id = '') {
      this.tagName = String(tag).toUpperCase();
      this.id = id;
      this.children = [];
      this._text = '';
      this.className = '';
      this.disabled = false;
      this.checked = false;
      this.type = '';
      this.value = '';
      this.attributes = {};
      const set = new Set();
      this.classList = {
        add: (n) => set.add(n),
        remove: (n) => set.delete(n),
        contains: (n) => set.has(n),
        toggle: (n, force) => {
          const on = force === undefined ? !set.has(n) : Boolean(force);
          if (on) set.add(n);
          else set.delete(n);
          return on;
        },
      };
    }
    set textContent(v) {
      this._text = String(v);
    }
    get textContent() {
      return this._text;
    }
    set innerHTML(v) {
      innerHtmlAssigned = true;
      sinkLog.push({ tag: this.tagName, id: this.id, value: String(v) });
    }
    set outerHTML(v) {
      innerHtmlAssigned = true;
      sinkLog.push({ tag: this.tagName, id: this.id, value: String(v) });
    }
    setAttribute(name, value) {
      this.attributes[name] = String(value);
    }
    getAttribute(name) {
      return this.attributes[name] ?? null;
    }
    addEventListener() {}
    focus() {
      globalThis.document.activeElement = this;
    }
    append(...nodes) {
      for (const node of nodes) this.children.push(node);
    }
    replaceChildren(...nodes) {
      this.children = nodes;
    }
    getContext() {
      return { measureText: () => ({ width: 10 }) };
    }
  }
  // 以真实 ui/index.html 的解析结果建 DOM：缺失任何控件都直接报错，不凭空捏造。
  const realIndexIds = parseHtmlById(fs.readFileSync(path.join(root, 'ui/index.html'), 'utf8'));
  const fakeDom = new Map();
  const fakeDocument = {
    activeElement: null,
    createElement: (tag) => new RecordingElement(tag),
    getElementById: (id) => {
      if (!realIndexIds.has(id)) throw new Error(`ui/index.html missing element #${id}`);
      if (!fakeDom.has(id)) {
        const spec = realIndexIds.get(id);
        fakeDom.set(id, new RecordingElement(spec.tag, id));
      }
      return fakeDom.get(id);
    },
    addEventListener() {},
  };
  const realDocument = globalThis.document;
  const realWindow = globalThis.window;
  globalThis.document = fakeDocument;
  globalThis.window = {
    location: { hash: '', pathname: '/', search: '' },
    history: { replaceState() {} },
    sessionStorage: { getItem: () => '', setItem() {}, removeItem() {} },
    addEventListener() {},
    devicePixelRatio: 1,
    confirm: () => true,
  };
  try {
    const { cacheDom, state } = await import('../ui/state.js');
    cacheDom();
    const { buildModel, renderAll } = await import('../ui/panels.js');
    const { renderPairingModal, syncPendingFromSnapshot } = await import('../ui/modals.js');
    state.actions = {
      handleActionResult() {},
      handleError() {},
      refreshState() {},
      startWithToken() {},
      switchFocusTo() {},
      removePeer() {},
      approvePendingPeer() {},
      startPairingFrom() {},
    };
    const xssName = '<img src=x onerror=alert(1)>';
    const snapshot = {
      device_id_hex: '03'.repeat(32),
      display_name: '本机',
      workspace: {
        rev: 7,
        author_id: '03'.repeat(32),
        placements: [
          { device_id: '01'.repeat(32), x: 0, y: 0 },
          { device_id: '02'.repeat(32), x: 100, y: 0 },
          { device_id: '03'.repeat(32), x: 200, y: 0 },
        ],
        groups: [
          { device_id: '01'.repeat(32), primary: 'a', online: true, screens: [{ id: 'a', x: 0, y: 0, w: 100, h: 100 }] },
          { device_id: '02'.repeat(32), primary: 'b', online: true, screens: [{ id: 'b', x: 0, y: 0, w: 100, h: 100 }] },
          { device_id: '03'.repeat(32), primary: 'm', online: true, screens: [{ id: 'm', x: 0, y: 0, w: 100, h: 100 }] },
        ],
        shared_edges: [],
      },
      peers: [
        { device_id_hex: '01'.repeat(32), display_name: xssName, online: true },
        { device_id_hex: '02'.repeat(32), display_name: xssName, online: true, revoked: true },
      ],
      pending_approvals: [{ device_id_hex: '02'.repeat(32), display_name: xssName, last_addrs: ['10.0.0.9:24800'] }],
      routing: { pointer_device: '01'.repeat(32), pointer_screen: 'a', focused_device: '03'.repeat(32), focused_screen: 'm' },
      switches: {},
      clipboard_max_bytes: 4 * 1024 * 1024,
      pending_pairings: [],
      capture_capabilities: { limitation_notice: xssName },
    };
    state.snapshot = snapshot;
    state.model = buildModel(snapshot);
    renderAll();
    syncPendingFromSnapshot({
      pending_pairings: [
        { session_id: 1, peer_name: xssName, role: 'Initiator', code: '123456' },
      ],
    });
    renderPairingModal();
    assert.equal(innerHtmlAssigned, false, 'production render paths must never assign innerHTML/outerHTML');
    // 文字必须原样进入 textContent（作为文本节点），不得被 HTML 解析。
    const allTexts = [];
    const walk = (node) => {
      if (!node) return;
      if (node._text) allTexts.push(node._text);
      for (const child of node.children || []) walk(child);
    };
    walk(fakeDom.get('deviceList'));
    walk(fakeDom.get('approvalList'));
    assert.ok(allTexts.includes(xssName), 'XSS device name must be rendered verbatim via textContent');
    assert.equal(fakeDom.get('pairingPeer').textContent, xssName, 'pairing peer name must use textContent');
    assert.equal(fakeDom.get('limitationText').textContent, xssName, 'limitation notice must use textContent');
    // 错误提示路径：配对失败时 err.message（含 HTML 注入载荷）只能进 textContent，不得走 innerHTML。
    const { startPairingFrom } = await import('../ui/modals.js');
    state.api = {
      startPairing: async () => {
        throw new Error(xssName);
      },
    };
    await startPairingFrom('10.0.0.9');
    assert.equal(
      fakeDom.get('pairingHint').textContent,
      `配对发起失败：${xssName}`,
      'pairing error hint must render via textContent',
    );
    assert.equal(innerHtmlAssigned, false, 'error notice path must never assign innerHTML/outerHTML');
    state.api = null;
    state.pendingPairings = [];
  } finally {
    globalThis.document = realDocument;
    if (realWindow === undefined) delete globalThis.window;
    else globalThis.window = realWindow;
  }
}

console.log(`canvas_geom golden fixtures OK (${fixture.scenarios.length} scenarios)`);
