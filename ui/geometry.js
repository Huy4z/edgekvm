// EdgeKVM 全局排布画布纯几何模块：磁吸算法、共享边/内接缝计算与严格防重叠推开。
// 默认阈值与 crates/kvm-layout/src/config.rs 的 LayoutConfig::default() 一一对应，
// 双端口径由 crates/kvm-layout/tests/fixtures/canvas_geom_golden.json 黄金夹具锁死。

export const GEOM_CONFIG = Object.freeze({ minOverlap: 24, snapDistance: 18, cornerSnapLimit: 12, inwardOffset: 2, touchEps: 0 });

const MIN_OVERLAP = GEOM_CONFIG.minOverlap;
const SNAP_DISTANCE = GEOM_CONFIG.snapDistance;
const CORNER_SNAP_LIMIT = GEOM_CONFIG.cornerSnapLimit;
const TOUCH_EPS = GEOM_CONFIG.touchEps;
const CORNER_SCORE_BONUS = 8;
const TWO_EDGE_BONUS = 4;
const MAX_TOP_VERTICALS = 3;
const MAX_TOP_HORIZONTALS = 3;
const MAX_TOP_CORNERS = 8;
const SEAM_EPS = 1;
const SEAM_MIN_LENGTH = 1;


/** 正面积重叠（仅相切不算重叠），对应 Rust `Rect::overlaps`。 */
export function overlaps(a, b) {
  return (
    Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x) > 0 &&
    Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y) > 0
  );
}

function overlapsAny(rects, obstacles) {
  return rects.some((rect) => obstacles.some((obstacle) => overlaps(rect, obstacle)));
}

/** 本机屏组各屏幕的世界逻辑矩形，字段与 Rust `DisplayGroup::world_screens` 一致。 */
export function worldScreens(device) {
  return device.screens.map((s) => ({
    deviceKey: device.key,
    screenId: s.id,
    x: device.x + s.x,
    y: device.y + s.y,
    w: s.w,
    h: s.h,
  }));
}

function deviceIdTag(deviceKey) {
  return String(deviceKey || '').toLowerCase();
}

/** 向零截断整除（与 Rust 整数 `/` 语义一致），用于共享边中点坐标。 */
const truncDiv = (a, b) => Math.trunc(a / b);

/** 按 UTF-8 字节序比较字符串（与 Rust `String::cmp` 一致），而非 JS 默认 UTF-16 码元序。 */
const UTF8 = new TextEncoder();
function compareUtf8(left, right) {
  const a = UTF8.encode(left);
  const b = UTF8.encode(right);
  const len = Math.min(a.length, b.length);
  for (let i = 0; i < len; i += 1) if (a[i] !== b[i]) return a[i] - b[i];
  return a.length - b.length;
}

function makeSharedEdge(vertical, pos, start, end, aDevice, aScreen, aSide, bDevice, bScreen, bSide) {
  const id = `${vertical ? 'v' : 'h'}:${deviceIdTag(aDevice)}:${aScreen}~${deviceIdTag(bDevice)}:${bScreen}@${pos}`;
  const base = { id, axis: vertical ? 'V' : 'H', vertical, pos, length: end - start, aDevice, aScreen, aSide, bDevice, bScreen, bSide };
  return vertical ? { ...base, x1: pos, y1: start, x2: pos, y2: end } : { ...base, x1: start, y1: pos, x2: end, y2: pos };
}

/**
 * 不同在线设备外轮廓紧贴且重合长度达标的共享边，对应 Rust `compute_shared_edges`。
 * 共享边 id 按字典序排序，端点 a 固定为左/上侧设备，与 Rust 输出逐字段一致。
 */
export function computeSharedEdges(devices, config = GEOM_CONFIG) {
  const minOverlap = config.minOverlap ?? config.min_overlap ?? MIN_OVERLAP;
  const touchEps = config.touchEps ?? config.touch_eps ?? TOUCH_EPS;
  const items = [];
  for (const device of devices) {
    if (!device.online) continue;
    for (const screen of worldScreens(device)) items.push(screen);
  }
  const edges = [];
  const emitVertical = (left, right) => {
    const y1 = Math.max(left.y, right.y);
    const y2 = Math.min(left.y + left.h, right.y + right.h);
    if (y2 - y1 < minOverlap) return;
    const pos = truncDiv(left.x + left.w + right.x, 2);
    edges.push(
      makeSharedEdge(true, pos, y1, y2, left.deviceKey, left.screenId, 'Right', right.deviceKey, right.screenId, 'Left'),
    );
  };
  const emitHorizontal = (top, bottom) => {
    const x1 = Math.max(top.x, bottom.x);
    const x2 = Math.min(top.x + top.w, bottom.x + bottom.w);
    if (x2 - x1 < minOverlap) return;
    const pos = truncDiv(top.y + top.h + bottom.y, 2);
    edges.push(
      makeSharedEdge(false, pos, x1, x2, top.deviceKey, top.screenId, 'Bottom', bottom.deviceKey, bottom.screenId, 'Top'),
    );
  };
  for (let i = 0; i < items.length; i += 1) {
    for (let j = i + 1; j < items.length; j += 1) {
      const a = items[i];
      const b = items[j];
      if (a.deviceKey === b.deviceKey) continue;
      if (overlaps(a, b)) continue;
      if (Math.abs(a.x + a.w - b.x) <= touchEps) emitVertical(a, b);
      else if (Math.abs(b.x + b.w - a.x) <= touchEps) emitVertical(b, a);
      if (Math.abs(a.y + a.h - b.y) <= touchEps) emitHorizontal(a, b);
      else if (Math.abs(b.y + b.h - a.y) <= touchEps) emitHorizontal(b, a);
    }
  }
  edges.sort((left, right) => compareUtf8(left.id, right.id));
  return edges;
}

/** 仅本机屏组内部相邻屏幕的接缝（虚线展示用），绝不参与共享边计算。 */
export function computeInternalSeams(screens) {
  const seams = [];
  const addVertical = (left, right) => {
    const y1 = Math.max(left.y, right.y);
    const y2 = Math.min(left.y + left.h, right.y + right.h);
    if (y2 - y1 < SEAM_MIN_LENGTH) return;
    const pos = (left.x + left.w + right.x) / 2;
    seams.push({ x1: pos, y1, x2: pos, y2 });
  };
  const addHorizontal = (top, bottom) => {
    const x1 = Math.max(top.x, bottom.x);
    const x2 = Math.min(top.x + top.w, bottom.x + bottom.w);
    if (x2 - x1 < SEAM_MIN_LENGTH) return;
    const pos = (top.y + top.h + bottom.y) / 2;
    seams.push({ x1, y1: pos, x2, y2: pos });
  };
  for (let i = 0; i < screens.length; i += 1) {
    for (let j = i + 1; j < screens.length; j += 1) {
      const a = screens[i];
      const b = screens[j];
      if (Math.abs(a.x + a.w - b.x) <= SEAM_EPS) addVertical(a, b);
      else if (Math.abs(b.x + b.w - a.x) <= SEAM_EPS) addVertical(b, a);
      if (Math.abs(a.y + a.h - b.y) <= SEAM_EPS) addHorizontal(a, b);
      else if (Math.abs(b.y + b.h - a.y) <= SEAM_EPS) addHorizontal(b, a);
    }
  }
  return seams;
}

const shifted = (rects, dx, dy) => rects.map((r) => ({ x: r.x + dx, y: r.y + dy, w: r.w, h: r.h }));
const localRects = (moving) => moving.screens.map((s) => ({ x: s.x, y: s.y, w: s.w, h: s.h }));

function obstacleRects(others, onlineOnly) {
  const out = [];
  for (const d of others) {
    if (onlineOnly && !d.online) continue;
    for (const s of worldScreens(d)) out.push({ x: s.x, y: s.y, w: s.w, h: s.h });
  }
  return out.sort((a, b) => a.x - b.x || a.y - b.y || a.w - b.w || a.h - b.h);
}

/**
 * 把重叠的本机屏组推到最近的合法位置，对应 Rust `resolve_overlap_position`。
 * 障碍物包含离线占位；先按较小重叠轴逐次推开，未收敛则在贴边候选里选最近合法点。
 */
export function resolveOverlapPosition(moving, startX, startY, others) {
  const rel = localRects(moving);
  const obstacles = obstacleRects(others, false);
  let x = startX;
  let y = startY;
  let pushed = false;

  for (let iter = 0; iter < 64; iter += 1) {
    const current = shifted(rel, x, y);
    let mi = -1;
    let oi = -1;
    for (let i = 0; i < current.length && mi < 0; i += 1) {
      for (let j = 0; j < obstacles.length; j += 1) {
        if (overlaps(current[i], obstacles[j])) {
          mi = i;
          oi = j;
          break;
        }
      }
    }
    if (mi < 0) break;
    const m = current[mi];
    const o = obstacles[oi];
    const ovX = Math.min(m.x + m.w, o.x + o.w) - Math.max(m.x, o.x);
    const ovY = Math.min(m.y + m.h, o.y + o.h) - Math.max(m.y, o.y);
    if (ovX <= ovY) {
      const mcx2 = 2 * m.x + m.w;
      const ocx2 = 2 * o.x + o.w;
      const dir = mcx2 < ocx2 ? -1 : mcx2 > ocx2 ? 1 : -1;
      x += dir * ovX;
    } else {
      const mcy2 = 2 * m.y + m.h;
      const ocy2 = 2 * o.y + o.h;
      const dir = mcy2 < ocy2 ? -1 : mcy2 > ocy2 ? 1 : -1;
      y += dir * ovY;
    }
    pushed = true;
  }

  if (!overlapsAny(shifted(rel, x, y), obstacles)) {
    return { x, y, pushed, stillOverlap: false };
  }

  const nearest = nearestNonOverlapping(rel, obstacles, startX, startY);
  if (nearest) {
    return {
      x: nearest.x,
      y: nearest.y,
      pushed: nearest.x !== startX || nearest.y !== startY || pushed,
      stillOverlap: false,
    };
  }
  return { x, y, pushed, stillOverlap: true };
}

function nearestNonOverlapping(rel, obstacles, startX, startY) {
  const xs = new Set([startX]);
  const ys = new Set([startY]);
  for (const m of rel) {
    for (const o of obstacles) {
      xs.add(o.x - (m.x + m.w));
      xs.add(o.x + o.w - m.x);
      ys.add(o.y - (m.y + m.h));
      ys.add(o.y + o.h - m.y);
    }
  }
  if (rel.length && obstacles.length) {
    let minLx = rel[0].x;
    let maxRx = rel[0].x + rel[0].w;
    let minTy = rel[0].y;
    let maxBy = rel[0].y + rel[0].h;
    for (const r of rel) {
      minLx = Math.min(minLx, r.x);
      maxRx = Math.max(maxRx, r.x + r.w);
      minTy = Math.min(minTy, r.y);
      maxBy = Math.max(maxBy, r.y + r.h);
    }
    let minOl = obstacles[0].x;
    let maxOr = obstacles[0].x + obstacles[0].w;
    let minOt = obstacles[0].y;
    let maxOb = obstacles[0].y + obstacles[0].h;
    for (const o of obstacles) {
      minOl = Math.min(minOl, o.x);
      maxOr = Math.max(maxOr, o.x + o.w);
      minOt = Math.min(minOt, o.y);
      maxOb = Math.max(maxOb, o.y + o.h);
    }
    xs.add(maxOr - minLx);
    xs.add(minOl - maxRx);
    ys.add(maxOb - minTy);
    ys.add(minOt - maxBy);
  }
  const sortedXs = Array.from(xs).sort((a, b) => a - b);
  const sortedYs = Array.from(ys).sort((a, b) => a - b);
  const legal = (cx, cy) => !overlapsAny(shifted(rel, cx, cy), obstacles);
  const distance = (cx, cy) => {
    const dx = cx - startX;
    const dy = cy - startY;
    return dx * dx + dy * dy;
  };
  let best = null;
  const consider = (cx, cy) => {
    if (!legal(cx, cy)) return;
    if (!best) {
      best = { x: cx, y: cy };
      return;
    }
    const d = distance(cx, cy);
    const bd = distance(best.x, best.y);
    if (d < bd || (d === bd && (cx < best.x || (cx === best.x && cy < best.y)))) {
      best = { x: cx, y: cy };
    }
  };
  for (const cx of sortedXs) consider(cx, startY);
  for (const cy of sortedYs) consider(startX, cy);
  if (!best) {
    for (const cx of sortedXs) {
      for (const cy of sortedYs) consider(cx, cy);
    }
  }
  return best;
}

/** 已贴靠且与移动设备形成共享边的设备，共享边数大于 0。 */
function edgesWithMoved(moving, x, y, others, config) {
  const placed = [...others, { ...moving, x, y }];
  return computeSharedEdges(placed, config).filter((edge) => edge.aDevice === moving.key || edge.bDevice === moving.key);
}

/**
 * 对目标位置执行磁吸贴边、角对齐、严格防重叠与悬空判定，
 * 与 Rust `snap_and_resolve` 返回同口径的 `x/y/snapped/detached/rejected/resolved` 及共享边列表。
 */
export function snapDevice(moving, current, target, others, config = GEOM_CONFIG) {
  const minOverlap = config.minOverlap ?? config.min_overlap ?? MIN_OVERLAP;
  const snapDistance = config.snapDistance ?? config.snap_distance ?? SNAP_DISTANCE;
  const cornerSnapLimit = config.cornerSnapLimit ?? config.corner_snap_limit ?? CORNER_SNAP_LIMIT;
  const rel = localRects(moving);
  const allObstacles = obstacleRects(others, false);
  const onlineObstacles = obstacleRects(others, true);
  const raw = shifted(rel, target.x, target.y);
  const rawOverlap = overlapsAny(raw, allObstacles);
  const cornerLimit = Math.min(Math.floor((snapDistance * 3) / 4), cornerSnapLimit);

  const verticals = [];
  const horizontals = [];
  const corners = [];
  // 磁吸候选一律按目标原始位置计算，与 Rust `snap_and_resolve` 的 `raw_rects` 同口径。
  for (const m of shifted(rel, target.x, target.y)) {
    const mL = m.x;
    const mR = m.x + m.w;
    const mT = m.y;
    const mB = m.y + m.h;
    for (const o of onlineObstacles) {
      const oL = o.x;
      const oR = o.x + o.w;
      const oT = o.y;
      const oB = o.y + o.h;
      const overlapY = Math.min(mB, oB) - Math.max(mT, oT);
      if (overlapY >= minOverlap) {
        const dxLeft = oL - mR;
        if (Math.abs(dxLeft) <= snapDistance) verticals.push({ delta: dxLeft, pos: oL, a: Math.min(mT, oT) - 12, b: Math.max(mB, oB) + 12 });
        const dxRight = oR - mL;
        if (Math.abs(dxRight) <= snapDistance) verticals.push({ delta: dxRight, pos: oR, a: Math.min(mT, oT) - 12, b: Math.max(mB, oB) + 12 });
      }
      const overlapX = Math.min(mR, oR) - Math.max(mL, oL);
      if (overlapX >= minOverlap) {
        const dyUp = oT - mB;
        if (Math.abs(dyUp) <= snapDistance) horizontals.push({ delta: dyUp, pos: oT, a: Math.min(mL, oL) - 12, b: Math.max(mR, oR) + 12 });
        const dyDown = oB - mT;
        if (Math.abs(dyDown) <= snapDistance) horizontals.push({ delta: dyDown, pos: oB, a: Math.min(mL, oL) - 12, b: Math.max(mR, oR) + 12 });
      }
      const mCorners = [[mL, mT], [mR, mT], [mL, mB], [mR, mB]];
      const oCorners = [[oL, oT], [oR, oT], [oL, oB], [oR, oB]];
      for (const [mcx, mcy] of mCorners) {
        for (const [ocx, ocy] of oCorners) {
          const cdx = ocx - mcx;
          const cdy = ocy - mcy;
          if (Math.abs(cdx) <= cornerLimit && Math.abs(cdy) <= cornerLimit && (cdx !== 0 || cdy !== 0)) {
            corners.push({
              dx: cdx,
              dy: cdy,
              score: Math.abs(cdx) + Math.abs(cdy) + CORNER_SCORE_BONUS,
              posA: ocx,
              posB: ocy,
            });
          }
        }
      }
    }
  }

  // 与 Rust `snap_and_resolve` 同口径的有界候选搜索与评分：
  // 竖/横轴各取最靠前的 3 条候选，再组合出双轴吸附（-TWO_EDGE_BONUS 提权）与角对齐候选。
  // 排序键带确定性几何次序，确保等距候选不受设备输入顺序影响。
  const axisKey = (a, b) =>
    Math.abs(a.delta) - Math.abs(b.delta) || a.pos - b.pos || a.a - b.a || a.b - b.b || a.delta - b.delta;
  verticals.sort(axisKey);
  horizontals.sort(axisKey);
  corners.sort((a, b) => a.score - b.score || a.dx - b.dx || a.dy - b.dy || a.posA - b.posA || a.posB - b.posB);

  const vTop = verticals.slice(0, MAX_TOP_VERTICALS);
  const hTop = horizontals.slice(0, MAX_TOP_HORIZONTALS);
  const candidates = [];
  for (const v of vTop) {
    candidates.push({ dx: v.delta, dy: 0, kind: 'Edge', score: Math.abs(v.delta) });
  }
  for (const h of hTop) {
    candidates.push({ dx: 0, dy: h.delta, kind: 'Edge', score: Math.abs(h.delta) });
  }
  for (const v of vTop) {
    for (const h of hTop) {
      candidates.push({
        dx: v.delta,
        dy: h.delta,
        kind: 'Edge',
        score: Math.abs(v.delta) + Math.abs(h.delta) - TWO_EDGE_BONUS,
      });
    }
  }
  for (const c of corners.slice(0, MAX_TOP_CORNERS)) {
    candidates.push({ dx: c.dx, dy: c.dy, kind: 'Corner', score: c.score });
  }
  candidates.sort(
    (a, b) =>
      a.score - b.score ||
      (a.kind === b.kind ? 0 : a.kind === 'Edge' ? -1 : 1) ||
      a.dx - b.dx ||
      a.dy - b.dy,
  );

  let chosen = null;
  for (const cand of candidates) {
    const candX = target.x + cand.dx;
    const candY = target.y + cand.dy;
    if (overlapsAny(shifted(rel, candX, candY), allObstacles)) continue;
    if (cand.kind === 'Edge' && edgesWithMoved(moving, candX, candY, others, config).length === 0) continue;
    chosen = cand;
    break;
  }

  let fx = target.x;
  let fy = target.y;
  let snapped = null;
  if (chosen) {
    fx = target.x + chosen.dx;
    fy = target.y + chosen.dy;
    snapped = chosen.kind;
  }

  let resolved = false;
  let rejected = false;
  if (overlapsAny(shifted(rel, fx, fy), allObstacles)) {
    const res = resolveOverlapPosition(moving, fx, fy, others);
    if (res.stillOverlap) {
      fx = current.x;
      fy = current.y;
      snapped = null;
      rejected = true;
    } else {
      fx = res.x;
      fy = res.y;
      resolved = res.pushed;
    }
  }

  const placed = [...others, { ...moving, x: fx, y: fy }];
  const mergedEdges = computeSharedEdges(placed, config);
  const movingEdges = mergedEdges.filter((edge) => edge.aDevice === moving.key || edge.bDevice === moving.key);
  const sharedEdgeCount = movingEdges.length;
  const detached = Boolean(moving.online) && sharedEdgeCount === 0;

  return {
    x: fx,
    y: fy,
    snapped,
    overlapAttempted: rawOverlap,
    resolved,
    rejected,
    detached,
    sharedEdgeCount,
    sharedEdges: movingEdges,
  };
}

/** 画布拖动预览用的简化落点：返回与 `snapDevice` 相同的最终 `{x, y}`。 */
export function snapPreview(moving, targetX, targetY, others, config = GEOM_CONFIG) {
  const result = snapDevice(moving, { x: targetX, y: targetY }, { x: targetX, y: targetY }, others, config);
  return { x: result.x, y: result.y };
}
