// EdgeKVM 全局排布画布几何与基础绘制原语：磁吸算法、共享边/内接缝计算与画布图元绘制。

const MIN_OVERLAP = 24;
const SNAP_DISTANCE = 18;
const TOUCH_EPS = 0.5;
const OVERLAP_EPS = 0.01;

export const COLORS = {
  bg: '#111214',
  grid: '#202327',
  panel: '#181a1d',
  line: '#2b2f36',
  lineStrong: '#3a3f48',
  seam: '#8b919a',
  text: '#d4d7dc',
  muted: '#8b919a',
  green: '#22c55e',
  blue: '#3b82f6',
  amber: '#eab308',
  red: '#ef4444',
};

export const FONT_SANS = '"Segoe UI", "Noto Sans SC", "Microsoft YaHei", sans-serif';
export const FONT_MONO = '"JetBrains Mono", "Cascadia Code", "DejaVu Sans Mono", Consolas, monospace';

export function clamp(value, min, max) {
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

export function worldScreens(device) {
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
export function computeSharedEdges(devices) {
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
      if (overlaps(a, b)) continue;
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

export function computeInternalSeams(screens) {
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

export function snapPreview(moving, targetX, targetY, others) {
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

export function drawBadge(ctx, text, x, y, options = {}) {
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

export function drawGrid(renderer) {
  const ctx = renderer.ctx;
  const steps = [100, 200, 400, 800, 1600, 3200, 6400];
  let step = steps[0];
  for (const candidate of steps) {
    step = candidate;
    if (candidate * renderer.view.scale >= 26) break;
  }
  const startX = Math.floor(renderer.view.x / step) * step;
  const endX = renderer.view.x + renderer.view.w;
  const startY = Math.floor(renderer.view.y / step) * step;
  const endY = renderer.view.y + renderer.view.h;
  ctx.strokeStyle = COLORS.grid;
  ctx.lineWidth = 1;
  ctx.beginPath();
  for (let x = startX; x <= endX; x += step) {
    const sx = Math.round(renderer.toScreenX(x)) + 0.5;
    ctx.moveTo(sx, 0);
    ctx.lineTo(sx, renderer.cssHeight);
  }
  for (let y = startY; y <= endY; y += step) {
    const sy = Math.round(renderer.toScreenY(y)) + 0.5;
    ctx.moveTo(0, sy);
    ctx.lineTo(renderer.cssWidth, sy);
  }
  ctx.stroke();
}

export function drawDeviceInternalSeams(renderer, device) {
  const ctx = renderer.ctx;
  const seams = computeInternalSeams(worldScreens(device));
  if (!seams.length) return;
  ctx.strokeStyle = COLORS.seam;
  ctx.lineWidth = 1;
  ctx.setLineDash([4, 4]);
  for (const seam of seams) {
    ctx.beginPath();
    ctx.moveTo(renderer.toScreenX(seam.x1), renderer.toScreenY(seam.y1));
    ctx.lineTo(renderer.toScreenX(seam.x2), renderer.toScreenY(seam.y2));
    ctx.stroke();
  }
  ctx.setLineDash([]);
}

export function drawSharedEdges(renderer, edges) {
  const ctx = renderer.ctx;
  for (const edge of edges) {
    const x1 = renderer.toScreenX(edge.x1);
    const y1 = renderer.toScreenY(edge.y1);
    const x2 = renderer.toScreenX(edge.x2);
    const y2 = renderer.toScreenY(edge.y2);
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

export function drawPointerCursor(renderer, routing) {
  const xy = Array.isArray(routing.pointerXy) ? routing.pointerXy : null;
  if (!xy || xy.length < 2) return;
  const ctx = renderer.ctx;
  const sx = renderer.toScreenX(Number(xy[0]));
  const sy = renderer.toScreenY(Number(xy[1]));
  if (!Number.isFinite(sx) || !Number.isFinite(sy)) return;
  if (sx < 0 || sy < 0 || sx > renderer.cssWidth || sy > renderer.cssHeight) return;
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
