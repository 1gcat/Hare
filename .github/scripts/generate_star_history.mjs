#!/usr/bin/env node
// 生成 Hare 仓库双主题（深/浅透明底）Star History 矢量趋势图。
//
// 零第三方依赖（要求 Node.js >= 20），通过 GitHub REST API 拉取实时 Star 时间戳，
// 使用严格单调的 Fritsch-Carlson 三次样条绘制平滑曲线，输出可直接嵌入 GitHub README 的静态 SVG。

import fs from "node:fs";
import path from "node:path";

const DEFAULT_REPO = "1gcat/Hare";
const MAX_EXACT_STARS = 3000;
const SAMPLE_PAGE_BUDGET = 18;

/**
 * 解析命令行参数。
 *
 * 参数：`argv` - 进程参数数组（不含 node 与脚本路径）。
 * 返回：包含 `repo`（仓库全名）与 `outDir`（输出目录）的配置对象。
 */
function parseArgs(argv) {
  let repo = process.env.GITHUB_REPOSITORY || DEFAULT_REPO;
  let outDir = "_star_history_out";
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--repo" && argv[i + 1]) {
      repo = argv[++i];
    } else if (arg === "--out-dir" && argv[i + 1]) {
      outDir = argv[++i];
    }
  }
  return { repo, outDir };
}

/**
 * 发起带认证头与错误检查的 GitHub API JSON 请求。
 *
 * 参数：`url` - 请求 URL；`token` - 可选 GitHub Token；`accept` - Accept 请求头。
 * 返回：解析后的 JSON 对象；非 2xx 响应时抛出包含状态码的错误。
 */
async function ghFetchJson(url, token, accept = "application/vnd.github+json") {
  const headers = {
    Accept: accept,
    "User-Agent": "Hare-Star-History-Generator",
    "X-GitHub-Api-Version": "2022-11-28",
  };
  if (token) {
    headers.Authorization = `Bearer ${token}`;
  }
  const res = await fetch(url, { headers });
  if (!res.ok) {
    const body = await res.text().catch(() => "");
    throw new Error(`GitHub API ${res.status} for ${url}: ${body.slice(0, 200)}`);
  }
  return res.json();
}

/**
 * 拉取仓库元数据与累积 Star 时间序列样本。
 *
 * 参数：`repo` - `owner/name` 格式仓库名；`token` - 可选 GitHub Token。
 * 返回：`{ createdAt, totalStars, samples }`，其中 `samples` 为按时间升序排列的 `{ time, count }` 数组。
 */
async function fetchStarSeries(repo, token) {
  const meta = await ghFetchJson(`https://api.github.com/repos/${repo}`, token);
  const createdAt = Date.parse(meta.created_at);
  const totalStars = Number(meta.stargazers_count) || 0;

  if (totalStars === 0) {
    return { createdAt, totalStars: 0, samples: [] };
  }

  const perPage = 100;
  const totalPages = Math.ceil(totalStars / perPage);
  const samples = [];

  if (totalStars <= MAX_EXACT_STARS) {
    let count = 0;
    for (let page = 1; page <= totalPages; page++) {
      const items = await ghFetchJson(
        `https://api.github.com/repos/${repo}/stargazers?per_page=${perPage}&page=${page}`,
        token,
        "application/vnd.github.star+json"
      );
      for (const item of items) {
        count++;
        const t = Date.parse(item.starred_at);
        if (Number.isFinite(t)) {
          samples.push({ time: t, count });
        }
      }
      if (items.length < perPage) break;
    }
  } else {
    // 超过阈值时对分页做等距采样（兼容 GitHub 400 页上限）
    const maxPage = Math.min(totalPages, 400);
    const pageSet = new Set([1, maxPage]);
    for (let i = 1; i < SAMPLE_PAGE_BUDGET - 1; i++) {
      const p = Math.round(1 + ((maxPage - 1) * i) / (SAMPLE_PAGE_BUDGET - 1));
      pageSet.add(p);
    }
    const pages = [...pageSet].sort((a, b) => a - b);
    for (const page of pages) {
      const items = await ghFetchJson(
        `https://api.github.com/repos/${repo}/stargazers?per_page=${perPage}&page=${page}`,
        token,
        "application/vnd.github.star+json"
      );
      if (items.length === 0) continue;
      const firstTime = Date.parse(items[0].starred_at);
      if (Number.isFinite(firstTime)) {
        samples.push({ time: firstTime, count: (page - 1) * perPage + 1 });
      }
      if (page === maxPage && items.length > 1) {
        const lastTime = Date.parse(items[items.length - 1].starred_at);
        if (Number.isFinite(lastTime)) {
          samples.push({ time: lastTime, count: (page - 1) * perPage + items.length });
        }
      }
    }
  }

  samples.sort((a, b) => a.time - b.time || a.count - b.count);
  return { createdAt, totalStars, samples };
}

/**
 * 将原始 Star 事件折叠为按 UTC 日对齐的累积曲线控制点，确保平缓期与增长期均真实可信。
 *
 * 参数：`createdAt` - 仓库创建时间戳（ms）；`totalStars` - 当前总 Star 数；`samples` - 原始样本；`nowMs` - 当前时间戳（ms）。
 * 返回：用于绘图的 `{ time, count }` 控制点数组，以及时间域 `[minTime, maxTime]`。
 */
function buildPlotPoints(createdAt, totalStars, samples, nowMs) {
  const DAY = 86_400_000;
  const startOfDay = (ms) => Math.floor(ms / DAY) * DAY;

  const firstStarTime = samples.length > 0 ? samples[0].time : nowMs;
  const minTime = startOfDay(Math.min(createdAt, firstStarTime));
  const maxTime = Math.max(nowMs, minTime + DAY);

  if (samples.length === 0 || totalStars === 0) {
    return {
      minTime,
      maxTime,
      points: [
        { time: minTime, count: 0 },
        { time: maxTime, count: 0 },
      ],
    };
  }

  // 按日归并（取当日最后一个事件时间与当日最终累计 Star 数）
  const byDay = new Map();
  for (const s of samples) {
    const dayKey = startOfDay(s.time);
    const prev = byDay.get(dayKey);
    if (!prev || s.count >= prev.count) {
      byDay.set(dayKey, { dayKey, time: s.time, count: s.count });
    }
  }
  const daily = [...byDay.values()].sort((a, b) => a.dayKey - b.dayKey);

  const points = [{ time: minTime, count: 0 }];

  // 在首日涨星前保留零值拐点，避免建仓至首星之间拉出虚假斜线
  const firstEventTime = samples[0].time;
  const preRiseTime = Math.max(minTime, firstEventTime - Math.min(DAY * 0.5, (firstEventTime - minTime) * 0.15));
  if (preRiseTime > minTime + DAY * 0.25) {
    points.push({ time: preRiseTime, count: 0 });
  }

  // 若全部 Star 集中在 1~2 天内，保留原始事件分辨率使上升沿更真实
  if (daily.length <= 2 && samples.length <= 50) {
    for (const s of samples) {
      const prev = points[points.length - 1];
      if (s.time - prev.time < 60_000 && prev.count > 0) {
        prev.time = s.time;
        prev.count = s.count;
      } else {
        points.push({ time: s.time, count: s.count });
      }
    }
  } else {
    for (const d of daily) {
      // 如果与上一有效日间隔超过 2 天，在前一天插入保持点避免过早斜拉
      const prev = points[points.length - 1];
      if (d.dayKey - startOfDay(prev.time) > DAY * 2 && d.dayKey - DAY > prev.time) {
        points.push({ time: d.dayKey - DAY, count: prev.count });
      }
      points.push({ time: d.time, count: d.count });
    }
  }

  const last = points[points.length - 1];
  const finalCount = Math.max(totalStars, last.count);
  if (maxTime > last.time + 60_000) {
    points.push({ time: maxTime, count: finalCount });
  } else {
    last.count = finalCount;
  }

  // 合并过密点（避免样条切线数值噪声）
  const span = maxTime - minTime;
  const minGap = span / 180;
  const deduped = [points[0]];
  for (let i = 1; i < points.length; i++) {
    const p = points[i];
    const prev = deduped[deduped.length - 1];
    if (i < points.length - 1 && p.time - prev.time < minGap) {
      prev.time = p.time;
      prev.count = Math.max(prev.count, p.count);
    } else {
      deduped.push({ time: p.time, count: Math.max(prev.count, p.count) });
    }
  }

  return { minTime, maxTime, points: deduped };
}

/**
 * 计算干净的整数 Y 轴刻度（杜绝 0.2 / 0.4 之类小数刻度）。
 *
 * 参数：`maxVal` - 数据最大 Star 数。
 * 返回：`{ maxY, ticks }`，包含纵轴上限与刻度值数组。
 */
function computeNiceYTicks(maxVal) {
  if (maxVal <= 0) return { maxY: 4, ticks: [0, 1, 2, 3, 4] };
  if (maxVal <= 4) {
    const top = Math.max(2, Math.ceil(maxVal));
    const ticks = [];
    for (let v = 0; v <= top; v++) ticks.push(v);
    return { maxY: top, ticks };
  }
  const targetSteps = 4;
  const rawStep = maxVal / targetSteps;
  const mag = Math.pow(10, Math.floor(Math.log10(rawStep)));
  const norm = rawStep / mag;
  let niceNorm;
  if (norm <= 1) niceNorm = 1;
  else if (norm <= 2) niceNorm = 2;
  else if (norm <= 2.5) niceNorm = 2.5;
  else if (norm <= 5) niceNorm = 5;
  else niceNorm = 10;

  let step = niceNorm * mag;
  if (step < 1) step = 1;
  if (step !== Math.floor(step)) step = Math.ceil(step);

  const maxY = Math.ceil(maxVal / step) * step;
  const ticks = [];
  for (let v = 0; v <= maxY; v += step) ticks.push(v);
  return { maxY, ticks };
}

/**
 * 格式化 Y 轴数值标签（超过千级使用紧凑 k 记法）。
 *
 * 参数：`n` - 整数 Star 数量。
 * 返回：可读字符串。
 */
function formatStarCount(n) {
  if (n >= 10000) return `${(n / 1000).toFixed(0)}k`;
  if (n >= 1000) return `${(n / 1000).toFixed(1).replace(/\.0$/, "")}k`;
  return String(n);
}

/**
 * 生成均匀分布的 X 轴日期刻度。
 *
 * 参数：`minTime` - 起始时间戳（ms）；`maxTime` - 结束时间戳（ms）；`count` - 目标刻度数量。
 * 返回：`{ time, label }[]`。
 */
function computeXTicks(minTime, maxTime, count = 6) {
  const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
  const spanDays = (maxTime - minTime) / 86_400_000;
  const rawTicks = [];
  const steps = Math.max(2, count - 1);
  for (let i = 0; i <= steps; i++) {
    const t = minTime + ((maxTime - minTime) * i) / steps;
    const d = new Date(t);
    const mon = MONTHS[d.getUTCMonth()];
    const day = d.getUTCDate();
    const yr = String(d.getUTCFullYear()).slice(-2);
    const label = spanDays > 300 ? `${mon} '${yr}` : `${mon} ${day}`;
    rawTicks.push({ time: t, label });
  }
  // 仓库极新时避免相邻日期标签重复
  const ticks = [];
  for (const tk of rawTicks) {
    if (ticks.length === 0 || ticks[ticks.length - 1].label !== tk.label) {
      ticks.push(tk);
    }
  }
  return ticks;
}

/**
 * 使用 Fritsch-Carlson 单调三次样条构建平滑 SVG 路径（保证单调不回勾、不跌破 0）。
 *
 * 参数：`pts` - 屏幕坐标点数组 `{ x, y }[]`（按 `x` 严格递增）。
 * 返回：SVG `d` 路径字符串。
 */
function buildMonotoneSplinePath(pts) {
  const n = pts.length;
  if (n === 0) return "";
  if (n === 1) return `M ${pts[0].x.toFixed(2)} ${pts[0].y.toFixed(2)}`;
  if (n === 2) {
    return `M ${pts[0].x.toFixed(2)} ${pts[0].y.toFixed(2)} L ${pts[1].x.toFixed(2)} ${pts[1].y.toFixed(2)}`;
  }

  const dx = new Array(n - 1);
  const dy = new Array(n - 1);
  const slopes = new Array(n - 1);
  for (let i = 0; i < n - 1; i++) {
    dx[i] = Math.max(1e-4, pts[i + 1].x - pts[i].x);
    dy[i] = pts[i + 1].y - pts[i].y;
    slopes[i] = dy[i] / dx[i];
  }

  const tangents = new Array(n);
  tangents[0] = slopes[0];
  tangents[n - 1] = slopes[n - 2];
  for (let i = 1; i < n - 1; i++) {
    if (slopes[i - 1] * slopes[i] <= 0) {
      tangents[i] = 0;
    } else {
      const w1 = 2 * dx[i] + dx[i - 1];
      const w2 = dx[i] + 2 * dx[i - 1];
      tangents[i] = (w1 + w2) / (w1 / slopes[i - 1] + w2 / slopes[i]);
    }
  }

  // Fritsch-Carlson 边界钳位，彻底消除过冲
  for (let i = 0; i < n - 1; i++) {
    if (Math.abs(slopes[i]) < 1e-6) {
      tangents[i] = 0;
      tangents[i + 1] = 0;
    } else {
      const a = tangents[i] / slopes[i];
      const b = tangents[i + 1] / slopes[i];
      const h = Math.hypot(a, b);
      if (h > 3) {
        const s = 3 / h;
        tangents[i] = s * a * slopes[i];
        tangents[i + 1] = s * b * slopes[i];
      }
    }
  }

  let d = `M ${pts[0].x.toFixed(2)} ${pts[0].y.toFixed(2)}`;
  for (let i = 0; i < n - 1; i++) {
    const seg = dx[i] / 3;
    const c1x = pts[i].x + seg;
    const c1y = pts[i].y + tangents[i] * seg;
    const c2x = pts[i + 1].x - seg;
    const c2y = pts[i + 1].y - tangents[i + 1] * seg;
    d += ` C ${c1x.toFixed(2)} ${c1y.toFixed(2)}, ${c2x.toFixed(2)} ${c2y.toFixed(2)}, ${pts[i + 1].x.toFixed(2)} ${pts[i + 1].y.toFixed(2)}`;
  }
  return d;
}

/**
 * 转义 XML 文本特殊字符。
 *
 * 参数：`str` - 原始文本。
 * 返回：安全 XML 文本。
 */
function escXml(str) {
  return String(str)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/**
 * 按指定深/浅主题渲染单张透明底 Star History SVG 字符串。
 *
 * 参数：`params` - 包含 `repo`、`totalStars`、`updatedDate`、`minTime`、`maxTime`、`points`、`theme`（`'dark'` | `'light'`）。
 * 返回：完整独立、零外部资源的 SVG 文本。
 */
function renderSvg({ repo, totalStars, updatedDate, minTime, maxTime, points, theme }) {
  const isDark = theme === "dark";
  const palette = isDark
    ? {
        cardFill: "rgba(255, 255, 255, 0.025)",
        cardStroke: "rgba(240, 246, 252, 0.12)",
        title: "#E6EDF3",
        muted: "#8B949E",
        grid: "rgba(240, 246, 252, 0.09)",
        axis: "rgba(240, 246, 252, 0.22)",
        accent: "#F06449",
        accentSoft: "rgba(240, 100, 73, 0.24)",
        accentFade: "rgba(240, 100, 73, 0.0)",
        pillBg: "rgba(240, 100, 73, 0.14)",
        pillBorder: "rgba(240, 100, 73, 0.36)",
        pillText: "#FF8B73",
        repoPillBg: "rgba(240, 246, 252, 0.06)",
        repoPillBorder: "rgba(240, 246, 252, 0.12)",
        dotRing: "rgba(240, 100, 73, 0.32)",
        dotCenter: "#0D1117",
      }
    : {
        cardFill: "rgba(15, 23, 42, 0.015)",
        cardStroke: "rgba(31, 35, 40, 0.12)",
        title: "#1F2328",
        muted: "#656D76",
        grid: "rgba(31, 35, 40, 0.08)",
        axis: "rgba(31, 35, 40, 0.20)",
        accent: "#D94826",
        accentSoft: "rgba(217, 72, 38, 0.18)",
        accentFade: "rgba(217, 72, 38, 0.0)",
        pillBg: "rgba(217, 72, 38, 0.09)",
        pillBorder: "rgba(217, 72, 38, 0.28)",
        pillText: "#C43B1B",
        repoPillBg: "rgba(31, 35, 40, 0.045)",
        repoPillBorder: "rgba(31, 35, 40, 0.11)",
        dotRing: "rgba(217, 72, 38, 0.24)",
        dotCenter: "#FFFFFF",
      };

  const W = 800;
  const H = 420;
  const padL = 68;
  const padR = 38;
  const padT = 86;
  const padB = 56;
  const plotW = W - padL - padR;
  const plotH = H - padT - padB;

  const { maxY, ticks: yTicks } = computeNiceYTicks(totalStars);
  const xTicks = computeXTicks(minTime, maxTime, 6);

  const mapX = (t) => padL + ((t - minTime) / Math.max(1, maxTime - minTime)) * plotW;
  const mapY = (v) => padT + plotH - (v / Math.max(1, maxY)) * plotH;

  const screenPts = points.map((p) => ({ x: mapX(p.time), y: mapY(p.count) }));
  const linePath = buildMonotoneSplinePath(screenPts);
  const firstPt = screenPts[0];
  const lastPt = screenPts[screenPts.length - 1];
  const baseY = padT + plotH;
  const areaPath = `${linePath} L ${lastPt.x.toFixed(2)} ${baseY.toFixed(2)} L ${firstPt.x.toFixed(2)} ${baseY.toFixed(2)} Z`;

  const gridLines = yTicks
    .map((v) => {
      const y = mapY(v);
      const isZero = v === 0;
      const stroke = isZero ? palette.axis : palette.grid;
      const dash = isZero ? "" : ' stroke-dasharray="4 4"';
      return `    <line x1="${padL}" y1="${y.toFixed(2)}" x2="${W - padR}" y2="${y.toFixed(2)}" stroke="${stroke}" stroke-width="1"${dash} />
    <text x="${padL - 12}" y="${(y + 4).toFixed(2)}" text-anchor="end" fill="${palette.muted}" font-size="12" font-variant-numeric="tabular-nums">${escXml(formatStarCount(v))}</text>`;
    })
    .join("\n");

  const xTickMarks = xTicks
    .map((tk, idx) => {
      const x = mapX(tk.time);
      const anchor = idx === 0 ? "start" : idx === xTicks.length - 1 ? "end" : "middle";
      return `    <line x1="${x.toFixed(2)}" y1="${baseY}" x2="${x.toFixed(2)}" y2="${baseY + 5}" stroke="${palette.axis}" stroke-width="1" />
    <text x="${x.toFixed(2)}" y="${baseY + 22}" text-anchor="${anchor}" fill="${palette.muted}" font-size="12">${escXml(tk.label)}</text>`;
    })
    .join("\n");

  const repoLabel = escXml(repo);
  const starBadgeText = `${formatStarCount(totalStars)} ${totalStars === 1 ? "Star" : "Stars"}`;
  const repoPillW = Math.max(88, repo.length * 7.6 + 22);
  const starPillW = Math.max(82, starBadgeText.length * 7.8 + 34);
  const gradId = `hareStarArea_${theme}`;
  const clipId = `harePlotClip_${theme}`;

  // 累积曲线单调不减，末端正上方空间数学保证不与曲线重叠
  const calloutX = lastPt.x;
  const calloutAnchor = "end";
  const calloutY = lastPt.y - 12;

  return `<svg xmlns="http://www.w3.org/2000/svg" width="${W}" height="${H}" viewBox="0 0 ${W} ${H}" role="img" aria-label="${repoLabel} Star History (${starBadgeText})">
  <defs>
    <linearGradient id="${gradId}" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="${palette.accentSoft}" />
      <stop offset="100%" stop-color="${palette.accentFade}" />
    </linearGradient>
    <clipPath id="${clipId}">
      <rect x="${padL}" y="${padT - 8}" width="${plotW + 8}" height="${plotH + 10}" />
    </clipPath>
  </defs>

  <style>
    text {
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "Noto Sans", Helvetica, Arial, sans-serif;
    }
  </style>

  <!-- 透明底微描边容器，兼容 GitHub 浅色 / 深色 / 暗灰 / 高对比度主题 -->
  <rect x="0.75" y="0.75" width="${W - 1.5}" height="${H - 1.5}" rx="14" fill="${palette.cardFill}" stroke="${palette.cardStroke}" stroke-width="1.2" />

  <!-- 顶栏标题与仓库标识 -->
  <g transform="translate(28, 24)">
    <path d="M10 1.4l2.47 5.01 5.53.8-4 3.9.94 5.51L10 14.02l-4.94 2.6.94-5.51-4-3.9 5.53-.8L10 1.4z" fill="${palette.accent}" />
    <text x="28" y="15" fill="${palette.title}" font-size="16" font-weight="600" letter-spacing="-0.01em">Star History</text>
    <g transform="translate(132, -2)">
      <rect x="0" y="0" width="${repoPillW.toFixed(0)}" height="24" rx="12" fill="${palette.repoPillBg}" stroke="${palette.repoPillBorder}" stroke-width="1" />
      <text x="${(repoPillW / 2).toFixed(1)}" y="16" text-anchor="middle" fill="${palette.muted}" font-size="12" font-weight="500">${repoLabel}</text>
    </g>
  </g>

  <!-- 右上角总 Star 徽章与更新时间 -->
  <g transform="translate(${(W - 28 - starPillW).toFixed(0)}, 22)">
    <rect x="0" y="0" width="${starPillW.toFixed(0)}" height="26" rx="13" fill="${palette.pillBg}" stroke="${palette.pillBorder}" stroke-width="1" />
    <path transform="translate(11, 5.5) scale(0.75)" d="M10 1.4l2.47 5.01 5.53.8-4 3.9.94 5.51L10 14.02l-4.94 2.6.94-5.51-4-3.9 5.53-.8L10 1.4z" fill="${palette.accent}" />
    <text x="${(starPillW / 2 + 7).toFixed(1)}" y="17.5" text-anchor="middle" fill="${palette.pillText}" font-size="12.5" font-weight="600" font-variant-numeric="tabular-nums">${escXml(starBadgeText)}</text>
  </g>

  <!-- 网格与坐标轴 -->
  <g>
${gridLines}
    <line x1="${padL}" y1="${padT}" x2="${padL}" y2="${baseY}" stroke="${palette.axis}" stroke-width="1" />
${xTickMarks}
  </g>

  <!-- 纵轴与底栏说明 -->
  <text x="20" y="${(padT + plotH / 2).toFixed(1)}" text-anchor="middle" fill="${palette.muted}" font-size="12" transform="rotate(-90 20 ${(padT + plotH / 2).toFixed(1)})">GitHub Stars</text>
  <text x="${W - padR}" y="${H - 12}" text-anchor="end" fill="${palette.muted}" font-size="11" opacity="0.8">Updated ${escXml(updatedDate)} UTC</text>

  <!-- 渐变面积填充与单调平滑曲线 -->
  <g clip-path="url(#${clipId})">
    <path d="${areaPath}" fill="url(#${gradId})" />
    <path d="${linePath}" fill="none" stroke="${palette.accent}" stroke-width="2.75" stroke-linecap="round" stroke-linejoin="round" />
  </g>

  <!-- 末端高亮节点与当前数值 -->
  <g>
    <circle cx="${lastPt.x.toFixed(2)}" cy="${lastPt.y.toFixed(2)}" r="8" fill="${palette.dotRing}" />
    <circle cx="${lastPt.x.toFixed(2)}" cy="${lastPt.y.toFixed(2)}" r="4.2" fill="${palette.accent}" stroke="${palette.dotCenter}" stroke-width="1.8" />
    <text x="${calloutX.toFixed(2)}" y="${calloutY.toFixed(2)}" text-anchor="${calloutAnchor}" fill="${palette.pillText}" font-size="12.5" font-weight="600" font-variant-numeric="tabular-nums">${escXml(formatStarCount(totalStars))}</text>
  </g>
</svg>
`;
}

async function main() {
  const { repo, outDir } = parseArgs(process.argv.slice(2));
  const token = process.env.GITHUB_TOKEN || process.env.GH_TOKEN || "";
  const nowMs = Date.now();
  const updatedDate = new Date(nowMs).toISOString().slice(0, 10);

  const { createdAt, totalStars, samples } = await fetchStarSeries(repo, token);
  const { minTime, maxTime, points } = buildPlotPoints(createdAt, totalStars, samples, nowMs);

  fs.mkdirSync(outDir, { recursive: true });
  for (const theme of ["dark", "light"]) {
    const svg = renderSvg({ repo, totalStars, updatedDate, minTime, maxTime, points, theme });
    const outPath = path.join(outDir, `star-history-${theme}.svg`);
    fs.writeFileSync(outPath, svg, "utf8");
    console.log(`Generated ${outPath} (${svg.length} bytes, ${totalStars} stars, ${points.length} pts)`);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
