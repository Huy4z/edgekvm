// EdgeKVM 全局排布画布：刚体本机屏组整体拖拽、本地拖动预览与共享边 / 焦点 / 鼠标所在屏渲染。

const MIN_OVERLAP = 24;
const SNAP_DISTANCE = 18;
const TOUCH_EPS = 0.5;
const OVERLAP_EPS = 0.01;

const COLORS = {
  bg: '#111214',
  grid: '#202327',
  panel: '#181a1d',
  line: '#2b2f36',
  lineStrong: '#2b2f36',
  seam: '#8b919a',
  text: '#d4d7dc',
  muted: '#8b919a',
  green: '#22c55e',
  blue: '#3b82f6',
  amber: '#eab308',
  red: '#ef4444',
};

const FONT_SANS = '"Segoe UI", "Noto Sans SC", "Microsoft YaHei", sans-serif';
const FONT_MONO = '"JetBrains Mono", "Cascadia Code", "DejaVu Sans Mono", Consolas, monospace';

function clamp(value, min, max) {
  return Math.max(min, Math.min(max, value));
}

function overlaps(a, b) {
  return (
    Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x) > OVERLAP_EPS &&
    Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y) > OVERLAP_EPS
  );
}

function overlapsAny(rects, obstacles) {
  for (const rect of rects) {
    for (const obstacle of obstacles) {
      if (overlaps(rect, obstacle)) return true;
    }
  }
  return false;
}

function worldScreens(device) {
  return device.screens.map((screen) => ({
    deviceKey: device.key,
    screenId: screen.id,
    x: device.x + screen.x,
    y: device.y + screen.y,
    w: screen.w,
    h: screen.h,
  }));
}

/** 仅在线且分属不同设备的屏幕外轮廓贴合、重合长度达标时才生成共享边。 */
function computeSharedEdges(devices) {
  const items = [];
  for (const device of devices) {
    if (!device.online) continue;
    for (const screen of worldScreens(device)) items.push(screen);
  }
  const edges = [];
  for (let i = 0; i < items.length; i += 1) {
    for (let j = i + 1; j < items.length; j += 1) {
      const a = items[i];
      const b = items[j];
      if (a.deviceKey === b.deviceKey) continue;
      if (Math.abs(a.x + a.w - b.x) <= TOUCH_EPS) {
        const y1 = Math.max(a.y, b.y);
        const y2 = Math.min(a.y + a.h, b.y + b.h);
        if (y2 - y1 >= MIN_OVERLAP) {
          const pos = (a.x + a.w + b.x) / 2;
          edges.push({ vertical: true, pos, x1: pos, y1, x2: pos, y2, length: y2 - y1, aDevice: a.deviceKey, bDevice: b.deviceKey });
        }
      } else if (Math.abs(b.x + b.w - a.x) <= TOUCH_EPS) {
        const y1 = Math.max(a.y, b.y);
        const y2 = Math.min(a.y + a.h, b.y + b.h);
        if (y2 - y1 >= MIN_OVERLAP) {
          const pos = (b.x + b.w + a.x) / 2;
          edges.push({ vertical: true, pos, x1: pos, y1, x2: pos, y2, length: y2 - y1, aDevice: a.deviceKey, bDevice: b.deviceKey });
        }
      }
      if (Math.abs(a.y + a.h - b.y) <= TOUCH_EPS) {
        const x1 = Math.max(a.x, b.x);
        const x2 = Math.min(a.x + a.w, b.x + b.w);
        if (x2 - x1 >= MIN_OVERLAP) {
          const pos = (a.y + a.h + b.y) / 2;
          edges.push({ vertical: false, pos, x1, y1: pos, x2, y2: pos, length: x2 - x1, aDevice: a.deviceKey, bDevice: b.deviceKey });
        }
      } else if (Math.abs(b.y + b.h - a.y) <= TOUCH_EPS) {
        const x1 = Math.max(a.x, b.x);
        const x2 = Math.min(a.x + a.w, b.x + b.w);
        if (x2 - x1 >= MIN_OVERLAP) {
          const pos = (b.y + b.h + a.y) / 2;
          edges.push({ vertical: false, pos, x1, y1: pos, x2, y2: pos, length: x2 - x1, aDevice: a.deviceKey, bDevice: b.deviceKey });
        }
      }
    }
  }
  return edges;
}

function computeInternalSeams(screens) {
  const seams = [];
  for (let i = 0; i < screens.length; i += 1) {
    for (let j = i + 1; j < screens.length; j += 1) {
      const a = screens[i];
      const b = screens[j];
      if (Math.abs(a.x + a.w - b.x) <= 1) {
        const y1 = Math.max(a.y, b.y);
        const y2 = Math.min(a.y + a.h, b.y + b.h);
        if (y2 - y1 >= 1) {
          const pos = (a.x + a.w + b.x) / 2;
          seams.push({ x1: pos, y1, x2: pos, y2 });
        }
      } else if (Math.abs(b.x + b.w - a.x) <= 1) {
        const y1 = Math.max(a.y, b.y);
        const y2 = Math.min(a.y + a.h, b.y + b.h);
        if (y2 - y1 >= 1) {
          const pos = (b.x + b.w + a.x) / 2;
          seams.push({ x1: pos, y1, x2: pos, y2 });
        }
      }
      if (Math.abs(a.y + a.h - b.y) <= 1) {
        const x1 = Math.max(a.x, b.x);
        const x2 = Math.min(a.x + a.w, b.x + b.w);
        if (x2 - x1 >= 1) {
          const pos = (a.y + a.h + b.y) / 2;
          seams.push({ x1, y1: pos, x2, y2: pos });
        }
      } else if (Math.abs(b.y + b.h - a.y) <= 1) {
        const x1 = Math.max(a.x, b.x);
        const x2 = Math.min(a.x + a.w, b.x + b.w);
        if (x2 - x1 >= 1) {
          const pos = (b.y + b.h + a.y) / 2;
          seams.push({ x1, y1: pos, x2, y2: pos });
        }
      }
    }
  }
  return seams;
}

function snapPreview(moving, targetX, targetY, others) {
  const local = moving.screens.map((screen) => ({
    x: targetX + screen.x,
    y: targetY + screen.y,
    w: screen.w,
    h: screen.h,
  }));
  const onlineObstacles = [];
  const allObstacles = [];
  for (const device of others) {
    for (const screen of worldScreens(device)) {
      const rect = { x: screen.x, y: screen.y, w: screen.w, h: screen.h };
      allObstacles.push(rect);
      if (device.online) onlineObstacles.push(rect);
    }
  }
  const vertical = [];
  const horizontal = [];
  for (const m of local) {
    const mRight = m.x + m.w;
    const mBottom = m.y + m.h;
    for (const o of onlineObstacles) {
      const overlapY = Math.min(mBottom, o.y + o.h) - Math.max(m.y, o.y);
      if (overlapY >= MIN_OVERLAP) {
        const dxLeft = o.x - mRight;
        if (Math.abs(dxLeft) <= SNAP_DISTANCE) vertical.push(dxLeft);
        const dxRight = o.x + o.w - m.x;
        if (Math.abs(dxRight) <= SNAP_DISTANCE) vertical.push(dxRight);
      }
      const overlapX = Math.min(mRight, o.x + o.w) - Math.max(m.x, o.x);
      if (overlapX >= MIN_OVERLAP) {
        const dyUp = o.y - mBottom;
        if (Math.abs(dyUp) <= SNAP_DISTANCE) horizontal.push(dyUp);
        const dyDown = o.y + o.h - m.y;
        if (Math.abs(dyDown) <= SNAP_DISTANCE) horizontal.push(dyDown);
      }
    }
  }
  vertical.sort((a, b) => Math.abs(a) - Math.abs(b));
  horizontal.sort((a, b) => Math.abs(a) - Math.abs(b));
  const bestV = vertical.length ? vertical[0] : null;
  const bestH = horizontal.length ? horizontal[0] : null;
  const candidates = [];
  if (bestV !== null && bestH !== null) {
    candidates.push({ dx: bestV, dy: bestH, score: Math.abs(bestV) + Math.abs(bestH) });
  }
  if (bestV !== null) candidates.push({ dx: bestV, dy: 0, score: Math.abs(bestV) + 0.1 });
  if (bestH !== null) candidates.push({ dx: 0, dy: bestH, score: Math.abs(bestH) + 0.1 });
  candidates.sort((a, b) => a.score - b.score);
  for (const candidate of candidates) {
    const fx = targetX + candidate.dx;
    const fy = targetY + candidate.dy;
    const testRects = moving.screens.map((screen) => ({
      x: fx + screen.x,
      y: fy + screen.y,
      w: screen.w,
      h: screen.h,
    }));
    if (overlapsAny(testRects, allObstacles)) continue;
    return { x: fx, y: fy };
  }
  return { x: targetX, y: targetY };
}

export class WorkspaceCanvas {
  constructor(canvas, handlers = {}) {
    this.canvas = canvas;
    this.ctx = canvas.getContext('2d');
    this.handlers = handlers;
    this.model = { devices: [], sharedEdges: [], routing: {} };
    this.drag = null;
    this.pendingPosition = null;
    this.cssWidth = 640;
    this.cssHeight = 420;
    this.dpr = 1;
    this.view = { x: 0, y: 0, w: 1920, h: 1080, scale: 0.5, offsetX: 0, offsetY: 0 };
    this.bindEvents();
    this.resize();
  }

  setModel(model) {
    this.model = model || { devices: [], sharedEdges: [], routing: {} };
    this.pendingPosition = null;
    this.render();
  }

  bindEvents() {
    this.canvas.addEventListener('pointerdown', (event) => this.onPointerDown(event));
    this.canvas.addEventListener('pointermove', (event) => this.onPointerMove(event));
    this.canvas.addEventListener('pointerup', (event) => this.onPointerEnd(event));
    this.canvas.addEventListener('pointercancel', (event) => this.onPointerEnd(event));
    window.addEventListener('resize', () => this.resize());
    if (typeof ResizeObserver !== 'undefined') {
      this.observer = new ResizeObserver(() => this.resize());
      this.observer.observe(this.canvas);
    }
  }

  resize() {
    const rect = this.canvas.getBoundingClientRect();
    const width = Math.max(1, Math.round(rect.width || this.canvas.clientWidth || 640));
    const height = Math.max(1, Math.round(rect.height || this.canvas.clientHeight || 420));
    const dpr = Math.min(2, window.devicePixelRatio || 1);
    this.cssWidth = width;
    this.cssHeight = height;
    this.dpr = dpr;
    const pixelWidth = Math.round(width * dpr);
    const pixelHeight = Math.round(height * dpr);
    if (this.canvas.width !== pixelWidth || this.canvas.height !== pixelHeight) {
      this.canvas.width = pixelWidth;
      this.canvas.height = pixelHeight;
    }
    this.render();
  }

  orderedDevices(devices) {
    return [...devices].sort((a, b) => {
      if (a.online === b.online) return 0;
      return a.online ? 1 : -1;
    });
  }

  devicesWithPositions() {
    const drag = this.drag;
    const pending = this.pendingPosition;
    return (this.model.devices || []).map((device) => {
      if (drag && drag.deviceKey === device.key) {
        return { ...device, x: drag.previewX, y: drag.previewY };
      }
      if (pending && pending.key === device.key) {
        return { ...device, x: pending.x, y: pending.y };
      }
      return device;
    });
  }

  computeView() {
    const baseDevices = this.model.devices || [];
    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    for (const device of baseDevices) {
      for (const screen of worldScreens(device)) {
        minX = Math.min(minX, screen.x);
        minY = Math.min(minY, screen.y);
        maxX = Math.max(maxX, screen.x + screen.w);
        maxY = Math.max(maxY, screen.y + screen.h);
      }
    }
    if (!Number.isFinite(minX)) {
      minX = 0;
      minY = 0;
      maxX = 1920;
      maxY = 1080;
    }
    const spanX = Math.max(1, maxX - minX);
    const spanY = Math.max(1, maxY - minY);
    const margin = Math.max(320, Math.max(spanX, spanY) * 0.22);
    const viewX = minX - margin;
    const viewY = minY - margin;
    const viewW = spanX + margin * 2;
    const viewH = spanY + margin * 2;
    const scale = Math.min(this.cssWidth / viewW, this.cssHeight / viewH) * 0.94;
    this.view = {
      x: viewX,
      y: viewY,
      w: viewW,
      h: viewH,
      scale: Math.max(0.0001, scale),
      offsetX: (this.cssWidth - viewW * scale) / 2,
      offsetY: (this.cssHeight - viewH * scale) / 2,
    };
  }

  toScreenX(worldX) {
    return this.view.offsetX + (worldX - this.view.x) * this.view.scale;
  }

  toScreenY(worldY) {
    return this.view.offsetY + (worldY - this.view.y) * this.view.scale;
  }

  toWorld(clientX, clientY) {
    const rect = this.canvas.getBoundingClientRect();
    const sx = clientX - rect.left;
    const sy = clientY - rect.top;
    return {
      x: (sx - this.view.offsetX) / this.view.scale + this.view.x,
      y: (sy - this.view.offsetY) / this.view.scale + this.view.y,
    };
  }

  findDeviceAt(world) {
    const devices = this.orderedDevices(this.devicesWithPositions());
    for (let i = devices.length - 1; i >= 0; i -= 1) {
      const device = devices[i];
      for (const screen of worldScreens(device)) {
        if (world.x >= screen.x && world.x <= screen.x + screen.w && world.y >= screen.y && world.y <= screen.y + screen.h) {
          return device;
        }
      }
    }
    return null;
  }

  clampTarget(device, targetX, targetY) {
    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    for (const screen of device.screens) {
      minX = Math.min(minX, screen.x);
      minY = Math.min(minY, screen.y);
      maxX = Math.max(maxX, screen.x + screen.w);
      maxY = Math.max(maxY, screen.y + screen.h);
    }
    if (!Number.isFinite(minX)) return { x: targetX, y: targetY };
    const pad = 18;
    const left = this.view.x + pad;
    const top = this.view.y + pad;
    const right = this.view.x + this.view.w - pad;
    const bottom = this.view.y + this.view.h - pad;
    const minOriginX = left - minX;
    const maxOriginX = right - maxX;
    const minOriginY = top - minY;
    const maxOriginY = bottom - maxY;
    return {
      x: minOriginX <= maxOriginX ? clamp(targetX, minOriginX, maxOriginX) : targetX,
      y: minOriginY <= maxOriginY ? clamp(targetY, minOriginY, maxOriginY) : targetY,
    };
  }

  onPointerDown(event) {
    if (event.button !== 0) return;
    this.computeView();
    const world = this.toWorld(event.clientX, event.clientY);
    const device = this.findDeviceAt(world);
    if (!device) return;
    if (!device.online) {
      if (this.handlers.onStatus) this.handlers.onStatus('「' + device.displayName + '」当前离线，本机屏组原地置灰占位，不能拖动。');
      return;
    }
    event.preventDefault();
    this.canvas.setPointerCapture(event.pointerId);
    this.drag = {
      deviceKey: device.key,
      pointerId: event.pointerId,
      startWorld: world,
      originX: device.x,
      originY: device.y,
      previewX: device.x,
      previewY: device.y,
      moved: false,
    };
    this.canvas.classList.add('is-dragging');
    this.render();
  }

  onPointerMove(event) {
    if (!this.drag) {
      const world = this.toWorld(event.clientX, event.clientY);
      const device = this.findDeviceAt(world);
      this.canvas.classList.toggle('can-grab', Boolean(device && device.online));
      return;
    }
    if (event.pointerId !== this.drag.pointerId) return;
    const world = this.toWorld(event.clientX, event.clientY);
    const movingDevice = (this.model.devices || []).find((item) => item.key === this.drag.deviceKey);
    if (!movingDevice) return;
    const rawX = Math.round(this.drag.originX + (world.x - this.drag.startWorld.x));
    const rawY = Math.round(this.drag.originY + (world.y - this.drag.startWorld.y));
    const clamped = this.clampTarget(movingDevice, rawX, rawY);
    const others = [];
    for (const item of this.model.devices || []) {
      if (item.key !== movingDevice.key) others.push(item);
    }
    const target = snapPreview({ ...movingDevice, x: clamped.x, y: clamped.y }, clamped.x, clamped.y, others);
    this.drag.previewX = target.x;
    this.drag.previewY = target.y;
    this.drag.moved = this.drag.previewX !== this.drag.originX || this.drag.previewY !== this.drag.originY;
    this.render();
  }

  onPointerEnd(event) {
    if (!this.drag || event.pointerId !== this.drag.pointerId) return;
    const drag = this.drag;
    try {
      this.canvas.releasePointerCapture(event.pointerId);
    } catch (_err) {
      // 指针已释放时忽略。
    }
    this.canvas.classList.remove('is-dragging');
    this.drag = null;
    if (drag.moved) {
      this.pendingPosition = { key: drag.deviceKey, x: drag.previewX, y: drag.previewY };
      if (this.handlers.onDragEnd) {
        this.handlers.onDragEnd(drag.deviceKey, drag.previewX, drag.previewY);
      }
    }
    this.render();
  }

  drawBadge(text, x, y, options = {}) {
    const ctx = this.ctx;
    const color = options.color || COLORS.text;
    const border = options.border || COLORS.line;
    const background = options.background || COLORS.panel;
    ctx.font = options.font || `600 11px ${FONT_SANS}`;
    const paddingX = 6;
    const height = 18;
    const width = Math.ceil(ctx.measureText(text).width) + paddingX * 2;
    const left = options.alignRight ? x - width : x;
    ctx.fillStyle = background;
    ctx.fillRect(left, y, width, height);
    ctx.strokeStyle = border;
    ctx.lineWidth = 1;
    ctx.strokeRect(left + 0.5, y + 0.5, width - 1, height - 1);
    ctx.fillStyle = color;
    ctx.textBaseline = 'middle';
    ctx.textAlign = 'left';
    ctx.fillText(text, left + paddingX, y + height / 2 + 0.5);
    return { left, width, height };
  }

  render() {
    const ctx = this.ctx;
    if (!ctx) return;
    this.computeView();
    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    ctx.fillStyle = COLORS.bg;
    ctx.fillRect(0, 0, this.cssWidth, this.cssHeight);
    this.drawGrid();

    const devices = this.devicesWithPositions();
    const ordered = this.orderedDevices(devices);
    const liveEdges =
      this.drag || this.pendingPosition ? computeSharedEdges(devices) : this.model.sharedEdges || [];
    const routing = this.model.routing || {};

    for (const device of ordered) this.drawDeviceScreens(device);
    for (const device of ordered) this.drawDeviceInternalSeams(device);
    for (const device of ordered) this.drawScreenHighlights(device, routing);
    this.drawSharedEdges(liveEdges);
    for (const device of ordered) this.drawDeviceBadges(device, liveEdges);
    for (const device of ordered) this.drawScreenBadges(device, routing);
    this.drawPointerCursor(routing);
  }

  drawGrid() {
    const ctx = this.ctx;
    const steps = [100, 200, 400, 800, 1600, 3200, 6400];
    let step = steps[0];
    for (const candidate of steps) {
      step = candidate;
      if (candidate * this.view.scale >= 26) break;
    }
    const startX = Math.floor(this.view.x / step) * step;
    const endX = this.view.x + this.view.w;
    const startY = Math.floor(this.view.y / step) * step;
    const endY = this.view.y + this.view.h;
    ctx.strokeStyle = COLORS.grid;
    ctx.lineWidth = 1;
    ctx.beginPath();
    for (let x = startX; x <= endX; x += step) {
      const sx = Math.round(this.toScreenX(x)) + 0.5;
      ctx.moveTo(sx, 0);
      ctx.lineTo(sx, this.cssHeight);
    }
    for (let y = startY; y <= endY; y += step) {
      const sy = Math.round(this.toScreenY(y)) + 0.5;
      ctx.moveTo(0, sy);
      ctx.lineTo(this.cssWidth, sy);
    }
    ctx.stroke();
  }

  drawDeviceScreens(device) {
    const ctx = this.ctx;
    for (const screen of worldScreens(device)) {
      const x = this.toScreenX(screen.x);
      const y = this.toScreenY(screen.y);
      const w = screen.w * this.view.scale;
      const h = screen.h * this.view.scale;
      ctx.fillStyle = device.online ? COLORS.panel : COLORS.panel;
      ctx.fillRect(x, y, w, h);
      ctx.save();
      ctx.beginPath();
      ctx.rect(x, y, w, h);
      ctx.clip();
      ctx.textBaseline = 'top';
      ctx.textAlign = 'left';
      ctx.fillStyle = device.online ? COLORS.text : COLORS.muted;
      ctx.font = `600 12px ${FONT_SANS}`;
      ctx.fillText(device.displayName, x + 8, y + 8);
      ctx.fillStyle = COLORS.muted;
      ctx.font = `10px ${FONT_MONO}`;
      const meta = `${screen.screenId} · ${screen.w}×${screen.h}`;
      if (h > 36) ctx.fillText(meta, x + 8, y + 24);
      if (!device.online && h > 52) {
        ctx.fillStyle = COLORS.muted;
        ctx.font = `10px ${FONT_SANS}`;
        ctx.fillText('离线 · 原地置灰占位', x + 8, y + 40);
      }
      ctx.restore();
      ctx.strokeStyle = device.online ? COLORS.line : COLORS.lineStrong;
      ctx.lineWidth = 1;
      ctx.setLineDash(device.online ? [] : [5, 4]);
      ctx.strokeRect(x + 0.5, y + 0.5, Math.max(0, w - 1), Math.max(0, h - 1));
      ctx.setLineDash([]);
    }
  }

  drawDeviceInternalSeams(device) {
    const ctx = this.ctx;
    const seams = computeInternalSeams(worldScreens(device));
    if (!seams.length) return;
    ctx.strokeStyle = COLORS.seam;
    ctx.lineWidth = 1;
    ctx.setLineDash([4, 4]);
    for (const seam of seams) {
      ctx.beginPath();
      ctx.moveTo(this.toScreenX(seam.x1), this.toScreenY(seam.y1));
      ctx.lineTo(this.toScreenX(seam.x2), this.toScreenY(seam.y2));
      ctx.stroke();
    }
    ctx.setLineDash([]);
  }

  drawScreenHighlights(device, routing) {
    const ctx = this.ctx;
    for (const screen of worldScreens(device)) {
      const x = this.toScreenX(screen.x);
      const y = this.toScreenY(screen.y);
      const w = screen.w * this.view.scale;
      const h = screen.h * this.view.scale;
      const isPointer =
        device.key === routing.pointerDevice && screen.screenId === routing.pointerScreen && device.online;
      const isFocus =
        device.key === routing.focusedDevice && screen.screenId === routing.focusedScreen && device.online;
      if (isPointer && !isFocus) {
        ctx.strokeStyle = COLORS.amber;
        ctx.lineWidth = 2;
        ctx.strokeRect(x + 1, y + 1, Math.max(0, w - 2), Math.max(0, h - 2));
      }
      if (isFocus) {
        ctx.strokeStyle = COLORS.blue;
        ctx.lineWidth = 2.5;
        ctx.strokeRect(x + 1.25, y + 1.25, Math.max(0, w - 2.5), Math.max(0, h - 2.5));
      }
      if (isPointer && isFocus) {
        ctx.strokeStyle = COLORS.amber;
        ctx.lineWidth = 1.5;
        ctx.strokeRect(x + 4, y + 4, Math.max(0, w - 8), Math.max(0, h - 8));
      }
    }
  }

  drawSharedEdges(edges) {
    const ctx = this.ctx;
    for (const edge of edges) {
      const x1 = this.toScreenX(edge.x1);
      const y1 = this.toScreenY(edge.y1);
      const x2 = this.toScreenX(edge.x2);
      const y2 = this.toScreenY(edge.y2);
      ctx.strokeStyle = COLORS.green;
      ctx.lineWidth = 4;
      ctx.beginPath();
      ctx.moveTo(x1, y1);
      ctx.lineTo(x2, y2);
      ctx.stroke();
      ctx.fillStyle = COLORS.green;
      for (const point of [[x1, y1], [x2, y2]]) {
        ctx.fillRect(point[0] - 3, point[1] - 3, 6, 6);
      }
      const screenLength = Math.hypot(x2 - x1, y2 - y1);
      if (screenLength >= 46 && edge.length) {
        const mx = (x1 + x2) / 2;
        const my = (y1 + y2) / 2;
        const label = `共享边 · ${Math.round(edge.length)}`;
        ctx.font = `600 10px ${FONT_MONO}`;
        const width = Math.ceil(ctx.measureText(label).width) + 10;
        ctx.fillStyle = COLORS.bg;
        ctx.fillRect(mx - width / 2, my - 9, width, 18);
        ctx.strokeStyle = COLORS.green;
        ctx.lineWidth = 1;
        ctx.strokeRect(mx - width / 2 + 0.5, my - 8.5, width - 1, 17);
        ctx.fillStyle = COLORS.green;
        ctx.textAlign = 'center';
        ctx.textBaseline = 'middle';
        ctx.fillText(label, mx, my + 0.5);
      }
    }
  }

  drawDeviceBadges(device, edges) {
    const screens = worldScreens(device);
    if (!screens.length) return;
    let minY = Infinity;
    let minX = Infinity;
    for (const screen of screens) {
      minY = Math.min(minY, screen.y);
      minX = Math.min(minX, screen.x);
    }
    const bx = this.toScreenX(minX);
    const by = Math.max(4, this.toScreenY(minY) - 24);
    const name = device.isLocal ? `${device.displayName}（本机）` : device.displayName;
    const nameBadge = this.drawBadge(name, bx, by, {
      color: device.online ? COLORS.text : COLORS.muted,
      border: device.online ? COLORS.lineStrong : COLORS.line,
    });
    if (!device.online) {
      this.drawBadge('离线', bx + nameBadge.width + 6, by, { color: COLORS.red, border: COLORS.red });
      return;
    }
    const incident = edges.some((edge) => edge.aDevice === device.key || edge.bDevice === device.key);
    if (!incident) {
      this.drawBadge('已拖开悬空 · 0 共享边', bx, by + 21, { color: COLORS.amber, border: COLORS.amber });
    }
  }

  drawScreenBadges(device, routing) {
    for (const screen of worldScreens(device)) {
      if (!device.online) continue;
      const x = this.toScreenX(screen.x);
      const y = this.toScreenY(screen.y);
      const w = screen.w * this.view.scale;
      const h = screen.h * this.view.scale;
      const isPointer = device.key === routing.pointerDevice && screen.screenId === routing.pointerScreen;
      const isFocus = device.key === routing.focusedDevice && screen.screenId === routing.focusedScreen;
      if (isFocus) {
        const badge = this.drawBadge('焦点屏幕', x + w - 6, y + 6, {
          color: COLORS.blue,
          border: COLORS.blue,
          alignRight: true,
        });
        if (routing.focusLocked) {
          this.drawBadge('焦点锁定', x + w - 6, y + 6 + badge.height + 4, {
            color: COLORS.amber,
            border: COLORS.amber,
            alignRight: true,
          });
        }
      }
      if (isPointer) {
        this.drawBadge('鼠标所在屏', x + 6, y + h - 24, {
          color: COLORS.amber,
          border: COLORS.amber,
        });
      }
    }
  }

  drawPointerCursor(routing) {
    const xy = Array.isArray(routing.pointerXy) ? routing.pointerXy : null;
    if (!xy || xy.length < 2) return;
    const ctx = this.ctx;
    const sx = this.toScreenX(Number(xy[0]));
    const sy = this.toScreenY(Number(xy[1]));
    if (!Number.isFinite(sx) || !Number.isFinite(sy)) return;
    if (sx < 0 || sy < 0 || sx > this.cssWidth || sy > this.cssHeight) return;
    ctx.strokeStyle = COLORS.amber;
    ctx.lineWidth = 1.5;
    ctx.beginPath();
    ctx.arc(sx, sy, 7, 0, Math.PI * 2);
    ctx.moveTo(sx - 11, sy);
    ctx.lineTo(sx - 3, sy);
    ctx.moveTo(sx + 3, sy);
    ctx.lineTo(sx + 11, sy);
    ctx.moveTo(sx, sy - 11);
    ctx.lineTo(sx, sy - 3);
    ctx.moveTo(sx, sy + 3);
    ctx.lineTo(sx, sy + 11);
    ctx.stroke();
    ctx.fillStyle = COLORS.amber;
    ctx.beginPath();
    ctx.arc(sx, sy, 1.8, 0, Math.PI * 2);
    ctx.fill();
  }
}
