// EdgeKVM 全局排布画布：刚体本机屏组整体拖拽、本地拖动预览与共享边 / 焦点 / 鼠标所在屏渲染。

import {
  COLORS,
  FONT_MONO,
  FONT_SANS,
  clamp,
  computeSharedEdges,
  drawBadge,
  drawDeviceInternalSeams,
  drawGrid,
  drawPointerCursor,
  drawSharedEdges,
  snapPreview,
  worldScreens,
} from './canvas_geom.js';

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

  setModel(model, options = {}) {
    this.model = model || { devices: [], sharedEdges: [], routing: {} };
    this.pendingPosition = options.pendingPosition || null;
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
    // 视口边界取整到整数逻辑像素后再夹紧，避免小数坐标进入 i32 请求字段。
    const left = Math.ceil(this.view.x + pad);
    const top = Math.ceil(this.view.y + pad);
    const right = Math.floor(this.view.x + this.view.w - pad);
    const bottom = Math.floor(this.view.y + this.view.h - pad);
    const minOriginX = Math.ceil(left - minX);
    const maxOriginX = Math.floor(right - maxX);
    const minOriginY = Math.ceil(top - minY);
    const maxOriginY = Math.floor(bottom - maxY);
    return {
      x: minOriginX <= maxOriginX ? clamp(Math.round(targetX), minOriginX, maxOriginX) : Math.round(targetX),
      y: minOriginY <= maxOriginY ? clamp(Math.round(targetY), minOriginY, maxOriginY) : Math.round(targetY),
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
      rawX: device.x,
      rawY: device.y,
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
    // 原始目标（整数夹紧结果）单独保留，提交后台引擎时不会把已解析的预览坐标二次解析；
    // 预览坐标仅用于拖动中的乐观渲染。
    const target = snapPreview({ ...movingDevice, x: clamped.x, y: clamped.y }, clamped.x, clamped.y, others);
    this.drag.rawX = clamped.x;
    this.drag.rawY = clamped.y;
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
        this.handlers.onDragEnd(drag.deviceKey, drag.rawX, drag.rawY, drag.previewX, drag.previewY);
      }
    }
    this.render();
  }

  render() {
    const ctx = this.ctx;
    if (!ctx) return;
    this.computeView();
    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    ctx.fillStyle = COLORS.bg;
    ctx.fillRect(0, 0, this.cssWidth, this.cssHeight);
    drawGrid(this);

    const devices = this.devicesWithPositions();
    const ordered = this.orderedDevices(devices);
    const liveEdges =
      this.drag || this.pendingPosition ? computeSharedEdges(devices) : this.model.sharedEdges || [];
    const routing = this.model.routing || {};

    for (const device of ordered) this.drawDeviceScreens(device);
    for (const device of ordered) drawDeviceInternalSeams(this, device);
    for (const device of ordered) this.drawScreenHighlights(device, routing);
    drawSharedEdges(this, liveEdges);
    for (const device of ordered) this.drawDeviceBadges(device, liveEdges);
    for (const device of ordered) this.drawScreenBadges(device, routing);
    drawPointerCursor(this, routing);
  }

  drawDeviceScreens(device) {
    const ctx = this.ctx;
    for (const screen of worldScreens(device)) {
      const x = this.toScreenX(screen.x);
      const y = this.toScreenY(screen.y);
      const w = screen.w * this.view.scale;
      const h = screen.h * this.view.scale;
      ctx.fillStyle = device.online ? COLORS.panel : COLORS.bg;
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
    const nameBadge = drawBadge(this.ctx, name, bx, by, {
      color: device.online ? COLORS.text : COLORS.muted,
      border: device.online ? COLORS.lineStrong : COLORS.line,
    });
    if (!device.online) {
      drawBadge(this.ctx, '离线', bx + nameBadge.width + 6, by, { color: COLORS.red, border: COLORS.red });
      return;
    }
    const incident = edges.some((edge) => edge.aDevice === device.key || edge.bDevice === device.key);
    if (!incident) {
      drawBadge(this.ctx, '已拖开悬空 · 0 共享边', bx, by + 21, { color: COLORS.amber, border: COLORS.amber });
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
        const badge = drawBadge(this.ctx, '焦点屏幕', x + w - 6, y + 6, {
          color: COLORS.blue,
          border: COLORS.blue,
          alignRight: true,
        });
        if (routing.focusLocked) {
          drawBadge(this.ctx, '焦点锁定', x + w - 6, y + 6 + badge.height + 4, {
            color: COLORS.amber,
            border: COLORS.amber,
            alignRight: true,
          });
        }
      }
      if (isPointer) {
        drawBadge(this.ctx, '鼠标所在屏', x + 6, y + h - 24, {
          color: COLORS.amber,
          border: COLORS.amber,
        });
      }
    }
  }
}
