// EdgeKVM 全局排布画布几何与基础绘制原语：re-export ui/geometry.js 几何算法，并绘制画布图元。

import {
  GEOM_CONFIG,
  computeInternalSeams,
  computeSharedEdges,
  overlaps,
  resolveOverlapPosition,
  snapDevice,
  snapPreview,
  worldScreens,
} from './geometry.js';

export {
  GEOM_CONFIG,
  computeInternalSeams,
  computeSharedEdges,
  overlaps,
  resolveOverlapPosition,
  snapDevice,
  snapPreview,
  worldScreens,
};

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
