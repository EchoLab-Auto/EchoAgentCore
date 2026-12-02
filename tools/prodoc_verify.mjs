#!/usr/bin/env node
/**
 * ProDoc 文档图几何校验。
 *
 * 由 `tools/prodoc_layout.py --verify` 调用，也可单独跑：
 *   PRODOC_CORE=<prodoc-core 的 JS bundle> node tools/prodoc_verify.mjs < graph.json
 *
 * 几何一律取自渲染器的 `prodoc-core` 实现——要么是它的构建产物（JS bundle，
 * `PRODOC_CORE` 指向 `pure.js` 这样的模块），要么是它的 TypeScript 源码
 * （`PRODOC_CORE` 指向 `src` 目录，需要 `tsx`）。本文件只负责采样与判定，
 * 不重写任何渲染算法：复写会与渲染器静默漂移，校验通过而画布上照样穿框，
 * 比没有校验更糟。
 *
 * 三项检查（分组已从格式中删除，故不再校验组区域）：
 *   框重叠    两框矩形相交（渲染器不会自动避让，重叠即视觉事故）
 *   连线穿框  按真实路由采样曲线，落入第三方框即失败
 *   边贴线    两条**不同源**的边长时间重合（视觉上分不清谁连谁）
 *
 * 「同源」指同一个父：一个父的扇形边必然在起点处重合，那不是缺陷，
 * 是扇形的定义——旧版没排除，于是每个多子父都会刷出一屏假阳性。
 */
import { readFileSync } from 'node:fs';
import { dirname, extname, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const CORE_PATH = process.env.PRODOC_CORE;
if (!CORE_PATH) {
  console.error('需要环境变量 PRODOC_CORE：指向 prodoc-core 的 JS bundle 或其 TypeScript 源码目录');
  process.exit(2);
}

/**
 * 解析 prodoc-core 的两种形态。
 *
 * TS 源码要用 `tsx` 跑（`node --import tsx`），由调用方保证；这里只负责
 * 按扩展名区分，并对缺文件给出可行动的报错——上游换过文件布局，
 * 直接 `import()` 抛 ERR_MODULE_NOT_FOUND 的栈对使用者毫无意义。
 */
const isModule = ['.js', '.mjs', '.cjs'].includes(extname(CORE_PATH));
const load = async (name) => {
  const target = isModule ? CORE_PATH : resolve(CORE_PATH, name);
  try {
    return await import(pathToFileURL(target).href);
  } catch (error) {
    console.error(
      `无法从 ${target} 加载几何实现（${error.code ?? error.message}）。\n` +
      `  PRODOC_CORE 应指向 prodoc-core 的构建产物（JS）或其 src 目录（TS，需 tsx）。\n` +
      `  校验故意不降级：拿不到真实实现时，任何"通过"都没有意义。`,
    );
    process.exit(2);
  }
};

const core = isModule ? await load() : await load('edge-router.ts');
const layoutModule = isModule ? core : await load('layout.ts');
const router = core.bezierRouter ?? layoutModule.bezierRouter;
const computeLayeredLayout = core.computeLayeredLayout ?? layoutModule.computeLayeredLayout;
if (typeof router !== 'function' || typeof computeLayeredLayout !== 'function') {
  console.error(
    `PRODOC_CORE=${CORE_PATH} 没有导出 bezierRouter / computeLayeredLayout。\n` +
    `  校验需要这两个函数来得到与画布一致的路由与长边拐点。`,
  );
  process.exit(2);
}

const SIDES = { t: 'top', r: 'right', b: 'bottom', l: 'left' };
const side = (s) => (s ? SIDES[s] : undefined);

const input = JSON.parse(readFileSync(0, 'utf8'));
const { boxes, relations } = input;
/** 流向：`lr` = 树自左向右（层在 x），`tb` = 自上而下（层在 y，上游默认）。 */
const direction = input.direction === 'lr' ? 'lr' : 'tb';
const byId = new Map(boxes.map((b) => [b.id, b]));

const overlapOf = (a, b) => {
  const ox = Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x);
  const oy = Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y);
  return ox > 0 && oy > 0 ? `${ox}×${oy}` : null;
};

/* ---------------- 1. 框重叠 ---------------- */
const boxHits = [];
for (let i = 0; i < boxes.length; i++) {
  for (let j = i + 1; j < boxes.length; j++) {
    const hit = overlapOf(boxes[i], boxes[j]);
    if (hit) boxHits.push(`${boxes[i].id} × ${boxes[j].id} 重叠 ${hit}`);
  }
}

/* ---------------- 2. 连线穿框 + 3. 边贴线 ---------------- */
// 与渲染器同一套：先用分层布局算长边拐点（虚拟节点位置），再交给路由器。
// `lr` 下把框的宽高对调再排——布局只认「层轴 = y」，转置就是它的左向右。
const dims = boxes.map((b) => ({
  id: b.id,
  w: direction === 'lr' ? b.h : b.w,
  h: direction === 'lr' ? b.w : b.h,
  fixedX: direction === 'lr' ? b.y : b.x,
  fixedY: direction === 'lr' ? b.x : b.y,
}));
const layered = computeLayeredLayout(
  dims,
  relations.map((r) => ({ from: r.from, to: r.to })),
  { iterations: 1, gapX: direction === 'lr' ? 72 : 80, gapY: direction === 'lr' ? 80 : 72 },
);
const waypointOf = (key) => {
  const raw = layered.routes.get(key) ?? [];
  return direction === 'lr' ? raw.map((p) => ({ x: p.y, y: p.x })) : raw;
};

/** 把 SVG path 的 d 属性按 40 段/曲线采样成折线 */
function sample(d) {
  const nums = d.match(/-?\d+(?:\.\d+)?/g).map(Number);
  const points = [{ x: nums[0], y: nums[1] }];
  let cur = { x: nums[0], y: nums[1] };
  for (let i = 2; i + 5 < nums.length; i += 6) {
    const c1 = { x: nums[i], y: nums[i + 1] };
    const c2 = { x: nums[i + 2], y: nums[i + 3] };
    const end = { x: nums[i + 4], y: nums[i + 5] };
    for (let t = 1; t <= 40; t++) {
      const u = t / 40;
      const v = 1 - u;
      points.push({
        x: v ** 3 * cur.x + 3 * v ** 2 * u * c1.x + 3 * v * u ** 2 * c2.x + u ** 3 * end.x,
        y: v ** 3 * cur.y + 3 * v ** 2 * u * c1.y + 3 * v * u ** 2 * c2.y + u ** 3 * end.y,
      });
    }
    cur = end;
  }
  return points;
}

const paths = relations.map((relation) => {
  const from = byId.get(relation.from);
  const to = byId.get(relation.to);
  // 流向轴上的默认出/入边，与渲染器 `direction` 分支同一条规则：
  // 两框在流向轴上不重叠 → 顺向出、逆向进；否则交给自动选边。
  const separated = direction === 'lr'
    ? from.x + from.w <= to.x || to.x + to.w <= from.x
    : from.y + from.h <= to.y || to.y + to.h <= from.y;
  const fallback = direction === 'lr'
    ? { fromSide: 'right', toSide: 'left' }
    : { fromSide: 'bottom', toSide: 'top' };
  const route = router({
    from: { x: from.x, y: from.y, w: from.w, h: from.h },
    to: { x: to.x, y: to.y, w: to.w, h: to.h },
    fromSide: side(relation.fromSide) ?? (separated ? fallback.fromSide : undefined),
    toSide: side(relation.toSide) ?? (separated ? fallback.toSide : undefined),
    waypoints: waypointOf(`${relation.from}->${relation.to}`),
  });
  return {
    key: `${relation.from} → ${relation.to}`,
    source: relation.from,
    points: sample(route.d),
    length: Math.hypot(route.x2 - route.x1, route.y2 - route.y1),
  };
});

// 判定「落入框内」时向内缩 2px：端点贴边中点是正常情况，不算穿透
const inside = (p, box, inset = 2) =>
  p.x > box.x + inset && p.x < box.x + box.w - inset &&
  p.y > box.y + inset && p.y < box.y + box.h - inset;

const crossHits = [];
for (const [index, relation] of relations.entries()) {
  for (const box of boxes) {
    if (box.id === relation.from || box.id === relation.to) continue;
    if (paths[index].points.some((p) => inside(p, box))) {
      crossHits.push(`${paths[index].key} 穿过 ${box.id}`);
      break;
    }
  }
}

// 贴线：一条边 35% 以上的采样点落在另一条边 8px 内，视觉上就是同一根线。
// 同源的扇形边不算——它们本来就共起点（见文件头）。
const braidHits = [];
for (let i = 0; i < paths.length; i++) {
  for (let j = i + 1; j < paths.length; j++) {
    if (paths[i].source === paths[j].source) continue;
    const a = paths[i];
    const b = paths[j];
    let near = 0;
    for (const p of a.points) {
      let best = Infinity;
      for (const q of b.points) {
        const d2 = (p.x - q.x) ** 2 + (p.y - q.y) ** 2;
        if (d2 < best) best = d2;
      }
      if (best < 64) near++;
    }
    const share = near / a.points.length;
    if (share > 0.35) {
      braidHits.push(`${a.key} 与 ${b.key} 贴线 ${(share * 100).toFixed(0)}%`);
    }
  }
}

/* ---------------- 报告 ---------------- */
const minX = Math.min(...boxes.map((b) => b.x));
const minY = Math.min(...boxes.map((b) => b.y));
const width = Math.max(...boxes.map((b) => b.x + b.w)) - minX;
const height = Math.max(...boxes.map((b) => b.y + b.h)) - minY;
const meanLength = paths.reduce((sum, p) => sum + p.length, 0) / (paths.length || 1);
const waypointEdges = [...layered.routes.values()].filter((v) => v.length).length;

console.log(`框 ${boxes.length} · 连线 ${relations.length} · 流向 ${direction} · 画布 ${width}×${height}`);
console.log(`平均边长 ${meanLength.toFixed(0)}px · 长边拐点 ${waypointEdges} 条`);

const report = (label, hits) => {
  console.log(`\n${label}: ${hits.length === 0 ? '✅ 无问题' : `❌ ${hits.length} 项`}`);
  for (const hit of hits) console.log(`  - ${hit}`);
};
report('框重叠', boxHits);
report('连线穿框', crossHits);
report('边贴线 (>35%)', braidHits);

const longest = [...paths].sort((a, b) => b.length - a.length).slice(0, 5);
if (longest.length) {
  console.log('\n最长 5 条边:');
  for (const p of longest) console.log(`  ${p.length.toFixed(0).padStart(5)}px  ${p.key}`);
}

const failed = boxHits.length + crossHits.length + braidHits.length;
process.exit(failed === 0 ? 0 : 1);
