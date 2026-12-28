import { invoke } from "@tauri-apps/api/core";
import type { SearchResult, VideoDetail, VideoItem, Category } from "../types";
import type { PlayerFailureKind } from "./playerDisplay";

export class ApiError extends Error {
  constructor(message: string, public readonly code: string) {
    super(message);
    this.name = "ApiError";
  }
}

function parseError(err: unknown): ApiError {
  const msg =
    typeof err === "string"
      ? err
      : err instanceof Error
        ? err.message
        : String(err);
  const i = msg.indexOf(":");
  if (i > 0)
    return new ApiError(msg.slice(i + 1).trim(), msg.slice(0, i).trim());
  return new ApiError(msg, "UNKNOWN");
}

// ─── 搜索会话 ────────────────────────────────────────────────────────────────

let searchSeq = 0;

/** 生成搜索会话 id：后端据此隔离增量事件、取消旧搜索 */
export function nextSearchId(): string {
  searchSeq += 1;
  return `${Date.now().toString(36)}-${searchSeq}`;
}

export async function searchVideo(
  searchId: string,
  keyword: string,
  typeId?: number,
  page?: number,
  area?: string,
  year?: number,
  categoryName?: string,
  collectAll?: boolean,
): Promise<SearchResult> {
  try {
    return await invoke<SearchResult>("search_video", {
      searchId,
      keyword,
      typeId: typeId ?? null,
      page: page ?? null,
      area: area ?? null,
      year: year ?? null,
      categoryName: categoryName ?? null,
      collectAll: collectAll ?? null,
    });
  } catch (e) {
    throw parseError(e);
  }
}

/** 取消指定搜索会话（不传则取消当前会话） */
export async function cancelSearch(searchId?: string): Promise<void> {
  try {
    await invoke("cancel_search", { searchId: searchId ?? null });
  } catch {
    /* ignore */
  }
}

export interface LocalSearchPage {
  items: VideoItem[];
  total: number;
}

/** 搜索本地片库（离线 / 弱网兜底） */
export async function searchLocal(
  keyword: string,
  limit = 60,
  offset = 0,
): Promise<LocalSearchPage> {
  try {
    return await invoke<LocalSearchPage>("search_local", {
      keyword: keyword || null,
      limit,
      offset,
    });
  } catch {
    return { items: [], total: 0 };
  }
}

/** 分类浏览：分类名由后端翻译成各源自己的「叶子分类」type_id，一次调用聚合多源。
 *  采集站的片子只挂在叶子分类上，前端不必再按二级分类逐个发请求。
 *  同一批并发请求可传同一个 searchId，共享会话互不取消。 */
export async function browseCategory(
  categoryName: string,
  page = 1,
  searchId?: string,
): Promise<SearchResult> {
  try {
    return await invoke<SearchResult>("browse_category", {
      searchId: searchId ?? nextSearchId(),
      categoryName,
      page,
    });
  } catch (e) {
    throw parseError(e);
  }
}

export async function getVideoDetail(
  sourceName: string,
  apiUrl: string,
  videoId: string,
): Promise<VideoDetail> {
  try {
    return await invoke<VideoDetail>("get_video_detail", {
      sourceName,
      apiUrl,
      videoId,
    });
  } catch (e) {
    throw parseError(e);
  }
}

export interface FallbackOutcome {
  tried: string[];
  active: VideoItem | null;
  detail: VideoDetail | null;
  resumeEpisode: string | null;
}

/** 按 core 的候选顺序尝试下一个来源（自动换源 / 打开详情均走这里） */
export async function playbackFallback(
  candidates: VideoItem[],
  tried: string[],
  episodeLabel: string,
  limit = 2,
  failure?: PlayerFailureKind | null,
): Promise<FallbackOutcome> {
  return invoke<FallbackOutcome>("playback_fallback", {
    candidates,
    tried,
    episodeLabel,
    limit,
    failure: failure ?? null,
  });
}

export interface LinePlan {
  index: number | null;
}

/** 同源多线路兜底决策（由 fm-core 统一计算下一条未尝试线路） */
export async function playbackLinePlan(
  active: number,
  total: number,
  tried: number[],
  failure?: PlayerFailureKind | null,
  prefer?: number[],
): Promise<LinePlan> {
  return invoke<LinePlan>("playback_line_plan", {
    active,
    total,
    tried,
    failure: failure ?? null,
    prefer: prefer && prefer.length > 0 ? prefer : null,
  });
}

export async function fetchCategories(): Promise<Category[]> {
  try {
    return await invoke<Category[]>("fetch_categories");
  } catch {
    return [];
  }
}

/** 获取指定一级分类的二级分类列表（只返回名称，id 因源而异） */
export async function fetchSubcategories(
  categoryName: string,
): Promise<Array<{ type_name: string }>> {
  try {
    return await invoke<Array<{ type_name: string }>>("fetch_subcategories", {
      categoryName,
    });
  } catch {
    return [];
  }
}

// ─── 本地视频代理 ────────────────────────────────────────────────────────────

export interface ProxyInfo {
  port: number;
  token: string;
}

let proxyInfoPromise: Promise<ProxyInfo> | null = null;

/** 获取代理端口与访问令牌（进程内只请求一次） */
export function getProxyInfo(): Promise<ProxyInfo> {
  if (!proxyInfoPromise) {
    proxyInfoPromise = invoke<ProxyInfo>("get_proxy_info").catch(() => ({
      port: 0,
      token: "",
    }));
  }
  return proxyInfoPromise;
}

/** 获取本地视频代理端口 */
export async function getProxyPort(): Promise<number> {
  return (await getProxyInfo()).port;
}

/** 把额外请求头编码成代理使用的 base64(JSON) */
export function encodeExtraHeaders(
  headers?: Record<string, string>,
): string | undefined {
  if (!headers || Object.keys(headers).length === 0) return undefined;
  try {
    return btoa(unescape(encodeURIComponent(JSON.stringify(headers))));
  } catch {
    return undefined;
  }
}

/** 还原 encodeExtraHeaders 的结果（跨窗口传递鉴权头时用） */
export function decodeExtraHeaders(
  encoded?: string | null,
): Record<string, string> | undefined {
  if (!encoded) return undefined;
  try {
    const json = decodeURIComponent(escape(atob(encoded)));
    const parsed = JSON.parse(json) as Record<string, string>;
    return Object.keys(parsed).length > 0 ? parsed : undefined;
  } catch {
    return undefined;
  }
}

/** 把任意 CDN 地址包装成本地代理地址（带访问令牌） */
export function buildProxyUrl(
  info: ProxyInfo,
  target: string,
  referer = "",
  extraHeaders?: Record<string, string>,
): string {
  if (!info.port) return target;
  let out = `http://127.0.0.1:${info.port}/proxy?url=${encodeURIComponent(
    target,
  )}&ref=${encodeURIComponent(referer)}`;
  const b64 = encodeExtraHeaders(extraHeaders);
  if (b64) out += `&hdr=${encodeURIComponent(b64)}`;
  if (info.token) out += `&tok=${encodeURIComponent(info.token)}`;
  return out;
}

/** 预取下一集：后台拉取清单并预热代理分块缓存；返回是否预热到内容 */
export async function prefetchMedia(
  url: string,
  referer?: string,
  headers?: Record<string, string>,
): Promise<boolean> {
  try {
    return await invoke<boolean>("prefetch_media", {
      url,
      referer: referer ?? null,
      hdr: encodeExtraHeaders(headers) ?? null,
    });
  } catch {
    return false;
  }
}

/**
 * 预取窗口：给定「当前位置还剩多少缓冲 / 线路延迟 / 后面还剩几集」，
 * 返回该往后预取的集数偏移（1 = 下一集）。
 *
 * 阈值与退避都在 `fm_media::prefetch` 里，这里不复制一份规则：
 * 命令不可用时退回最保守的「只预取下一集」，而不是自己算一个深度。
 */
export async function prefetchPlan(
  bufferMs: number,
  latencyMs?: number,
  remaining = 0,
): Promise<number[]> {
  try {
    return await invoke<number[]>("prefetch_plan", {
      bufferMs: Math.max(0, Math.round(bufferMs)),
      latencyMs: latencyMs != null && latencyMs > 0 ? Math.round(latencyMs) : null,
      remaining,
    });
  } catch {
    return remaining > 0 ? [1] : [];
  }
}

// ─── 多线路竞速 / 代理统计 ────────────────────────────────────────────────────

export interface MediaLine {
  url: string;
  referer?: string;
  headers?: Record<string, string>;
}

export interface MediaLineRank {
  /** 对应传入 lines 的下标 */
  index: number;
  ok: boolean;
  latencyMs: number;
  acceptRanges: boolean;
  size: number;
  host: string;
  status: number;
}

/** 并发探测同一集的多条线路，返回按可用性 + 延迟排序的下标顺序 */
export async function raceMediaLines(
  lines: MediaLine[],
  budgetMs?: number,
): Promise<MediaLineRank[]> {
  try {
    return await invoke<MediaLineRank[]>("race_media_lines", {
      lines: lines.map((line) => ({
        url: line.url,
        referer: line.referer ?? "",
        hdr: encodeExtraHeaders(line.headers) ?? null,
      })),
      budgetMs: budgetMs ?? null,
    });
  } catch {
    return [];
  }
}

export interface CacheStats {
  bytes: number;
  blocks: number;
  files: number;
  hits: number;
  misses: number;
}

export interface HostStat {
  host: string;
  ok: number;
  fail: number;
  ewmaMs: number;
  cooling: boolean;
}

export interface ProxyStats {
  port: number;
  blocks: CacheStats;
  whole: CacheStats;
  hosts: HostStat[];
  disk: DiskStats | null;
}

/** 代理分块缓存与线路健康统计 */
export async function getProxyStats(): Promise<ProxyStats | null> {
  try {
    return await invoke<ProxyStats>("proxy_stats");
  } catch {
    return null;
  }
}

// ─── 源健康巡检 ───────────────────────────────────────────────────────────────
//
// 判定（连通性 EWMA、连续失败冷却、出片率、四级分级）全在 Rust 侧的
// fm_media::health::HealthTracker；前端只渲染快照，不再自己算一遍好坏。

export type HealthVerdict = "unknown" | "down" | "shaky" | "healthy";

export interface HealthSnapshot {
  key: string;
  ok: number;
  fail: number;
  consecutiveFails: number;
  ewmaMs: number | null;
  cooling: boolean;
  verdict: HealthVerdict;
  /** 出片率：连上之后真拿到内容的比例；没有样本时 null */
  yieldRate: number | null;
  probes: number;
  ageMs: number;
}

/** 一轮巡检里单个源的结果 */
export interface SourceProbe {
  url: string;
  reachable: boolean;
  viaProxy: boolean;
  latencyMs: number;
  produced: boolean;
  error: string | null;
}

export async function sourceHealthReport(): Promise<HealthSnapshot[]> {
  try {
    return await invoke<HealthSnapshot[]>("source_health_report");
  } catch {
    return [];
  }
}

/** 巡检源；不传 urls 就试全部启用源（后端限并发、单源限时） */
export async function sourceInspect(urls?: string[]): Promise<SourceProbe[]> {
  return await invoke<SourceProbe[]>("source_inspect", {
    urls: urls && urls.length > 0 ? urls : null,
  });
}

// ─── 离线下载 ─────────────────────────────────────────────────────────────────
//
// 队列与退避全在 Rust 侧（fm-media::download 的纯状态机 + 代理的磁盘缓存），
// 前端只是订阅快照：这样下载不会随页面切换而中断，也不会出现两份进度口径。

export type DownloadState =
  | "queued"
  | "running"
  | "paused"
  | "completed"
  | "failed"
  | "cancelled";

export interface DownloadTask {
  id: string;
  title: string;
  episode: string;
  filename: string;
  state: DownloadState;
  total: number;
  done: number;
  nextBlock: number;
  percent: number;
  attempts: number;
  error: string | null;
  retryInMs: number;
}

export interface DownloadSummary {
  total: number;
  active: number;
  queued: number;
  completed: number;
  failed: number;
  bytesDone: number;
}

export interface DiskStats {
  bytes: number;
  blocks: number;
  streams: number;
  completeStreams: number;
  hits: number;
  misses: number;
}

export interface DownloadSnapshot {
  tasks: DownloadTask[];
  summary: DownloadSummary;
  diskEnabled: boolean;
  disk: DiskStats | null;
}

const EMPTY_SNAPSHOT: DownloadSnapshot = {
  tasks: [],
  summary: { total: 0, active: 0, queued: 0, completed: 0, failed: 0, bytesDone: 0 },
  diskEnabled: true,
  disk: null,
};

/** 加入下载队列；失败时把后端的中文原因抛给调用方显示 */
export async function downloadAdd(
  url: string,
  title: string,
  episode: string,
  referer?: string,
  headers?: Record<string, string>,
): Promise<DownloadSnapshot> {
  return await invoke<DownloadSnapshot>("download_add", {
    url,
    referer: referer ?? null,
    hdr: encodeExtraHeaders(headers) ?? null,
    title,
    episode,
  });
}

export async function downloadList(): Promise<DownloadSnapshot> {
  try {
    return await invoke<DownloadSnapshot>("download_list");
  } catch {
    return EMPTY_SNAPSHOT;
  }
}

export type DownloadAction = "pause" | "resume" | "cancel" | "remove";

export async function downloadControl(
  id: string,
  action: DownloadAction,
): Promise<DownloadSnapshot> {
  return await invoke<DownloadSnapshot>("download_control", { id, action });
}

/** 删除任务并释放它占用的磁盘块（正在下载的任务后端会先拒绝） */
export async function downloadRemove(id: string): Promise<DownloadSnapshot> {
  return await downloadControl(id, "remove");
}

export async function downloadClear(): Promise<DownloadSnapshot> {
  try {
    return await invoke<DownloadSnapshot>("download_clear");
  } catch {
    return EMPTY_SNAPSHOT;
  }
}

/** 导出已下完的一集；不传 target 就落到应用数据目录的 downloads 下 */
export async function downloadExport(
  id: string,
  target?: string,
): Promise<{ path: string; bytes: number }> {
  return await invoke<{ path: string; bytes: number }>("download_export", {
    id,
    target: target ?? null,
  });
}

// ─── 清晰度档位 / 片头片尾跳过 ────────────────────────────────────────────────

export interface QualityLevel {
  index: number;
  height: number;
  bitrate: number;
}

/** 按质量偏好从 hls level 列表挑一档；返回 null 表示保持 ABR 自动码率 */
export async function pickQualityLevel(
  levels: QualityLevel[],
  quality: string,
): Promise<number | null> {
  try {
    return await invoke<number | null>("quality_pick_level", {
      levels,
      quality,
    });
  } catch {
    return null;
  }
}

export interface SkipPlan {
  /** 实际起播位置（已叠加片头跳过） */
  seekTo: number;
  /** 到达该时间点即视为播完（触发连播）；无片尾设置时为 null */
  outroAt: number | null;
}

/** 按剧片头/片尾跳过：由 fm-core 统一计算起播位置与播完判定点 */
export async function seriesSkipPlan(
  resume: number,
  duration: number,
  intro: number,
  outro: number,
): Promise<SkipPlan | null> {
  try {
    return await invoke<SkipPlan>("series_skip_plan", {
      resume,
      duration,
      intro,
      outro,
    });
  } catch {
    return null;
  }
}

/** 播放期间防休眠（桌面端系统级；Android 由浏览器 Wake Lock 兜底） */
export async function setKeepAwake(active: boolean): Promise<void> {
  try {
    await invoke("set_keep_awake", { active });
  } catch {
    /* ignore */
  }
}

// ─── 悬浮小窗（桌面端）────────────────────────────────────────────────────────

export interface FloatEpisode {
  label: string;
  url: string;
  referer?: string;
}

export interface FloatRequest {
  /** 原始播放地址（小窗内自行拼代理地址） */
  src: string;
  referer?: string;
  /** base64(JSON)，与代理地址的 hdr 参数一致 */
  hdr?: string | null;
  title: string;
  episode: string;
  onTop?: boolean;
  autoNext?: boolean;
  queue?: FloatEpisode[];
  /** 同一集的其他线路，小窗里放不出来时按顺序换线 */
  alts?: FloatEpisode[];
}

/** 打开（或复用）悬浮小窗 */
export async function floatOpen(request: FloatRequest): Promise<boolean> {
  try {
    await invoke("float_open", { request });
    return true;
  } catch {
    return false;
  }
}

/** 关闭悬浮小窗并把焦点交回主窗口 */
export async function floatClose(): Promise<void> {
  try {
    await invoke("float_close");
  } catch {
    /* ignore */
  }
}

/** 小窗置顶开关 */
export async function floatSetOntop(onTop: boolean): Promise<void> {
  try {
    await invoke("float_set_ontop", { onTop });
  } catch {
    /* ignore */
  }
}

/** 小窗首次加载时取回待播内容 */
export async function floatTake(): Promise<FloatRequest | null> {
  try {
    return await invoke<FloatRequest | null>("float_take");
  } catch {
    return null;
  }
}

/** 从后端读某一集的进度（跨窗口同步用：小窗写的进度主窗口内存里没有） */
export async function fetchStoredProgress(
  title: string,
  episode: string,
): Promise<number> {
  try {
    return await invoke<number>("progress_get", { title, episode });
  } catch {
    return 0;
  }
}

/** 交接播放前把位置同步落库，等它写完再开下一个窗口 */
export async function persistProgress(
  title: string,
  episode: string,
  seconds: number,
): Promise<void> {
  try {
    await invoke("progress_set", { title, episode, seconds });
  } catch {
    /* ignore */
  }
}

export interface ProxyModeInfo {
  has_tun: boolean;
  has_http_proxy: boolean;
}

/** 检测系统代理模式 */
export async function checkProxyMode(): Promise<ProxyModeInfo> {
  try {
    return await invoke<ProxyModeInfo>("check_proxy_mode");
  } catch {
    return { has_tun: false, has_http_proxy: false };
  }
}

// ─── 源配置 ──────────────────────────────────────────────────────────────────

export interface SourceRow {
  name: string;
  url: string;
  kind: string;
  builtin: boolean;
  enabled: boolean;
}

export interface TvboxRow {
  url: string;
  builtin: boolean;
  enabled: boolean;
}

export async function listSources(): Promise<SourceRow[]> {
  try {
    return await invoke<SourceRow[]>("source_list");
  } catch {
    return [];
  }
}

export async function addSource(name: string, url: string): Promise<SourceRow> {
  try {
    return await invoke<SourceRow>("source_add", { name, url });
  } catch (e) {
    throw parseError(e);
  }
}

export async function removeSource(url: string): Promise<void> {
  try {
    await invoke("source_remove", { url });
  } catch (e) {
    throw parseError(e);
  }
}

export async function setSourceEnabled(
  url: string,
  enabled: boolean,
): Promise<void> {
  try {
    await invoke("source_set_enabled", { url, enabled });
  } catch (e) {
    throw parseError(e);
  }
}

export async function listTvboxConfigs(): Promise<TvboxRow[]> {
  try {
    return await invoke<TvboxRow[]>("tvbox_list");
  } catch {
    return [];
  }
}

export async function addTvboxConfig(url: string): Promise<TvboxRow> {
  try {
    return await invoke<TvboxRow>("tvbox_add", { url });
  } catch (e) {
    throw parseError(e);
  }
}

export async function removeTvboxConfig(url: string): Promise<void> {
  try {
    await invoke("tvbox_remove", { url });
  } catch (e) {
    throw parseError(e);
  }
}

export async function setTvboxEnabled(
  url: string,
  enabled: boolean,
): Promise<void> {
  try {
    await invoke("tvbox_set_enabled", { url, enabled });
  } catch (e) {
    throw parseError(e);
  }
}

/** 重新收集启用的源（含重新拉取 TVBox 配置） */
export async function reloadSources(): Promise<number> {
  try {
    return await invoke<number>("sources_reload");
  } catch {
    return 0;
  }
}

// ─── Hentai-Park 插件源（短剧频道）────────────────────────────────────────────

export interface ParkFeedInfo {
  key: string;
  label: string;
}

export interface ParkSourceInfo {
  key: string;
  name: string;
  homepage: string;
  /** 源说明（如红果官网只公开前几集） */
  description: string;
  /** 是否标注需要代理/VPN */
  vpn_hint: boolean;
  /** 离线自检：运行时能否加载该插件 */
  ready: boolean;
  error: string | null;
  /** 插件声明的列表（推荐 / 最新 / 分类 / 排行榜等） */
  feeds: ParkFeedInfo[];
  default_feed: string;
}

/** 播放地址（park_videos 返回的原始结构） */
export interface ParkVideoSource {
  quality?: number;
  label?: string;
  url: string;
  headers?: Record<string, string>;
  preferred?: boolean;
  format?: string;
}

/** 列表分页结果 */
export interface ParkPage {
  items: VideoItem[];
  has_more: boolean;
}

/** 是否检测到代理（用于短剧频道的代理状态提示） */
export async function parkProxyAvailable(): Promise<boolean> {
  try {
    return await invoke<boolean>("park_proxy_available");
  } catch {
    return false;
  }
}

/** 当前可用的短剧源：未检测到代理时只返回可直连的源（如红果官网） */
export async function parkListSources(): Promise<ParkSourceInfo[]> {
  try {
    return await invoke<ParkSourceInfo[]>("park_list_sources");
  } catch {
    return [];
  }
}

/** 在某个 AI 短剧源内搜索（失败抛出） */
export async function parkSearch(
  key: string,
  keyword: string,
  page = 1,
): Promise<VideoItem[]> {
  try {
    return await invoke<VideoItem[]>("park_search", { key, keyword, page });
  } catch (e) {
    throw parseError(e);
  }
}

/** 拉取某个 AI 短剧源的列表（失败抛出，由界面提示重试） */
export async function parkFeed(
  key: string,
  feed: string,
  page = 1,
  options?: Record<string, unknown>,
): Promise<ParkPage> {
  try {
    return await invoke<ParkPage>("park_feed", {
      key,
      feed,
      page,
      options: options ?? {},
    });
  } catch (e) {
    throw parseError(e);
  }
}

/** 获取某个 AI 短剧作品的详情（失败抛出） */
export async function parkDetail(
  key: string,
  id: string,
): Promise<VideoDetail> {
  try {
    return await invoke<VideoDetail>("park_detail", { key, id });
  } catch (e) {
    throw parseError(e);
  }
}

/** 解析某个作品某集的播放地址（含 CDN 鉴权 headers，失败抛出） */
export async function parkVideos(
  key: string,
  id: string,
  episode: string,
): Promise<ParkVideoSource[]> {
  try {
    return await invoke<ParkVideoSource[]>("park_videos", {
      key,
      id,
      episode,
    });
  } catch (e) {
    throw parseError(e);
  }
}
