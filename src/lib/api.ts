import { invoke } from "@tauri-apps/api/core";
import type { SearchResult, VideoDetail, VideoItem, Category } from "../types";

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

export async function searchVideo(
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

/** 按分类名浏览：各源 type_id 不同，名称由后端翻译成每源真实 type_id */
export async function searchCategory(
  categoryName: string,
  page = 1,
  collectAll = true,
): Promise<SearchResult> {
  return searchVideo(
    "",
    undefined,
    page,
    undefined,
    undefined,
    categoryName,
    collectAll,
  );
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

/** 获取本地视频代理端口 */
export async function getProxyPort(): Promise<number> {
  try {
    return await invoke<number>("get_proxy_port");
  } catch {
    return 0;
  }
}

/** 预取下一集：后台拉取清单并预热代理分片缓存，失败不影响播放 */
export async function prefetchMedia(
  url: string,
  referer?: string,
): Promise<void> {
  try {
    await invoke("prefetch_media", {
      url,
      referer: referer ?? null,
    });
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

// ─── Hentai-Park 插件源（AI 短剧）────────────────────────────────────────────

export interface ParkFeedInfo {
  key: string;
  label: string;
}

export interface ParkSourceInfo {
  key: string;
  name: string;
  homepage: string;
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

/** 是否检测到代理（决定「AI 短剧」入口是否可用） */
export async function parkProxyAvailable(): Promise<boolean> {
  try {
    return await invoke<boolean>("park_proxy_available");
  } catch {
    return false;
  }
}

/** 已接入的 AI 短剧源；未检测到代理时后端返回空数组 */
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
