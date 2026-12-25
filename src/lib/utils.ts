import { SOURCE_NAME_MAP, type VideoItem } from "../types";

/** 标题标准化：去空格、转小写、去标点，用于去重比较 */
export function normalizeTitle(title: string): string {
  return title
    .replace(/\s+/g, "")
    .replace(/[·•、，。：""《》「」『』（）()]/g, "")
    .toLowerCase();
}

/** 合并增量搜索结果（按「源 + id」去重，保留不同源的同一部片） */
export function mergeSearchResults(
  existing: VideoItem[],
  incoming: VideoItem[],
): VideoItem[] {
  const seen = new Set(
    existing.map((i) => `${i.source.api_url}|${i.id}`),
  );
  const fresh = incoming.filter(
    (i) => !seen.has(`${i.source.api_url}|${i.id}`),
  );
  if (fresh.length === 0) return existing;
  return [...existing, ...fresh];
}

// ─── 按标题聚合 ─────────────────────────────────────────────────────────────
//
// 同一部片在多个采集源都会出现（海报一模一样）。列表里铺 5 张同样的卡会
// 消耗注意力，也会让用户不知道该点哪个源。这里按标准化标题聚合成一张卡，
// 详情页再让用户切换来源。

export interface TitleGroup {
  key: string;
  title: string;
  poster: string;
  year: string;
  area: string;
  remark: string;
  /** 同一部片在不同源的条目，按集数从多到少排序 */
  candidates: VideoItem[];
}

/** 候选源排序权重：集数 > 热度 > 评分 */
function candidateWeight(item: VideoItem): number {
  return (
    (item.episodes?.length ?? 0) * 1_000_000 +
    (item.hits ?? 0) * 1_000 +
    (item.score ?? 0)
  );
}

/** 把扁平结果按标题聚合，保留全部候选源 */
export function groupByTitle(items: VideoItem[]): TitleGroup[] {
  const map = new Map<string, TitleGroup>();

  for (const item of items) {
    const key = normalizeTitle(item.title);
    if (!key) continue;

    const group = map.get(key);
    if (!group) {
      map.set(key, {
        key,
        title: item.title,
        poster: item.poster,
        year: item.year,
        area: item.area,
        remark: item.remark,
        candidates: [item],
      });
      continue;
    }

    group.candidates.push(item);
    if (!group.poster && item.poster) group.poster = item.poster;
    if (!group.year && item.year) group.year = item.year;
    if (!group.area && item.area) group.area = item.area;
    if (!group.remark && item.remark) group.remark = item.remark;
  }

  const groups = Array.from(map.values());
  for (const group of groups) {
    group.candidates.sort((a, b) => candidateWeight(b) - candidateWeight(a));
    const best = group.candidates[0];
    // 用集数最多的那条的标题与备注展示，避免出现「更新至 3 集」这类旧信息
    group.title = best.title;
    group.remark = best.remark || group.remark;
    if (best.poster) group.poster = best.poster;
  }
  return groups;
}

/** 搜索结果的组级相关性排序：完全匹配 > 前缀 > 包含 > 无关，同档再按标题接近程度 */
export function sortGroupsByQuery(
  groups: TitleGroup[],
  query: string,
): TitleGroup[] {
  const q = normalizeTitle(query);
  if (!q) return groups;
  const rank = (key: string) => {
    if (key === q) return 0;
    if (key.startsWith(q)) return 1;
    if (key.includes(q)) return 2;
    return 3;
  };
  return [...groups].sort((a, b) => {
    const diff = rank(a.key) - rank(b.key);
    if (diff !== 0) return diff;
    return a.key.length - b.key.length;
  });
}

// ─── 最近观看类型（读写逻辑在 lib/store.ts）───────────────────────────────────
//
// 记录「看了哪部片、哪一集」，首页顶部据此提供继续观看入口。
// 只存重新打开详情所需的最小信息（源 api + 视频 id + 集数标签）。

export interface RecentEntry {
  title: string;
  poster: string;
  id: string;
  apiUrl: string;
  sourceName: string;
  episode: string;
  /** 最近一次播放的时间戳 */
  at: number;
}

// ─── 剧集匹配（与 fm-core::playback 的规则保持一致）────────────────────────────

function stripGroupPrefix(label: string): string {
  const trimmed = label.trim();
  const pos = trimmed.lastIndexOf("·");
  return pos === -1 ? trimmed : trimmed.slice(pos + 1).trim();
}

function episodeNumber(label: string): number | null {
  const match = stripGroupPrefix(label).match(/\d+/);
  return match ? Number.parseInt(match[0], 10) : null;
}

/** 把秒数格式化为 mm:ss / h:mm:ss（续播提示、进度展示用） */
export function formatClock(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return "00:00";
  const total = Math.floor(seconds);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  const mm = String(minutes).padStart(2, "0");
  const ss = String(secs).padStart(2, "0");
  return hours > 0 ? `${hours}:${mm}:${ss}` : `${mm}:${ss}`;
}

/** 在剧集列表里定位目标集：完全一致 → 去分组前缀一致 → 集数数字一致 */
export function findEpisodeIndex(
  episodes: Array<{ label: string }>,
  target: string | undefined,
): number {
  const wanted = (target || "").trim();
  if (!wanted || episodes.length === 0) return -1;
  const exact = episodes.findIndex((ep) => ep.label.trim() === wanted);
  if (exact !== -1) return exact;
  const cleanWanted = stripGroupPrefix(wanted);
  const byClean = episodes.findIndex(
    (ep) => stripGroupPrefix(ep.label) === cleanWanted,
  );
  if (byClean !== -1) return byClean;
  const wantedNumber = episodeNumber(wanted);
  if (wantedNumber !== null) {
    return episodes.findIndex((ep) => episodeNumber(ep.label) === wantedNumber);
  }
  return -1;
}

/** 获取来源的中文显示名 */
export function getSourceDisplayName(rawName: string): string {
  // 精确匹配
  if (SOURCE_NAME_MAP[rawName]) return SOURCE_NAME_MAP[rawName];

  const lower = rawName.toLowerCase();
  // 按 key 长度降序排列，避免短 key（如 "qq"）误匹配长名称
  const entries = Object.entries(SOURCE_NAME_MAP).sort(
    (a, b) => b[0].length - a[0].length,
  );
  for (const [key, display] of entries) {
    if (lower.includes(key)) return display;
  }

  // 兜底：原样返回
  return rawName;
}

/** 清洗剧集标签：去掉源名前缀（如 "量子源·第01集" → "第01集"） */
export function cleanEpisodeLabel(label: string): string {
  const idx = label.indexOf("·");
  return idx !== -1 ? label.slice(idx + 1) : label;
}

// 12 组 Apple 风格渐变配色，覆盖色相环
const GRADIENTS = [
  ["#007aff", "#5856d6"], // 蓝→紫
  ["#ff2d55", "#ff9500"], // 红→橙
  ["#34c759", "#5ac8fa"], // 绿→青
  ["#ff9500", "#ffcc00"], // 橙→黄
  ["#5856d6", "#ff2d55"], // 紫→粉
  ["#5ac8fa", "#007aff"], // 青→蓝
  ["#ffcc00", "#ff9500"], // 黄→橙
  ["#ff2d55", "#5856d6"], // 粉→紫
  ["#34c759", "#007aff"], // 绿→蓝
  ["#ff9500", "#ff2d55"], // 橙→红
  ["#5ac8fa", "#34c759"], // 青→绿
  ["#5856d6", "#5ac8fa"], // 紫→青
];

/** 根据标题生成一致的渐变背景样式（无封面时的后备） */
export function posterFallbackStyle(title: string): React.CSSProperties {
  let hash = 0;
  for (let i = 0; i < title.length; i++) {
    hash = title.charCodeAt(i) + ((hash << 5) - hash);
  }
  const idx = Math.abs(hash) % GRADIENTS.length;
  const [from, to] = GRADIENTS[idx];
  return {
    background: `linear-gradient(135deg, ${from} 0%, ${to} 100%)`,
  };
}
