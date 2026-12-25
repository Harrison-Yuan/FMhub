// ═══════════════════════════════════════════════════════════════════════════════
// 前端数据层：设置 / 播放进度 / 最近观看 / 收藏
//
// 数据统一落后端 SQLite（fm-core::storage），启动时 hydrate 到内存供同步读取；
// 写入走「内存 + 异步落库」。网页预览（无 Tauri）或后端不可用时回退 localStorage。
// 旧版 localStorage 数据会在首次启动时自动导入一次。
// ═══════════════════════════════════════════════════════════════════════════════

import { invoke } from "@tauri-apps/api/core";
import type { RecentEntry } from "./utils";

export interface FavoriteEntry {
  title: string;
  poster: string;
  id: string;
  apiUrl: string;
  sourceName: string;
  /** 收藏时间（毫秒时间戳） */
  at: number;
}

interface ProgressRow {
  title: string;
  episode: string;
  seconds: number;
}

interface StoreState {
  settings: Record<string, string>;
  progress: Record<string, number>;
  recent: RecentEntry[];
  favorites: FavoriteEntry[];
}

const state: StoreState = {
  settings: {},
  progress: {},
  recent: [],
  favorites: [],
};

let hydrated = false;
let usingBackend = false;

const PROGRESS_PREFIX = "mediafree:progress:";
const RECENT_KEY = "mediafree:recent";
const FAVORITES_KEY = "mediafree:favorites";
const TV_KEY = "mediafree:tv";
const AUTO_NEXT_KEY = "mediafree:auto-next";
const MIGRATED_KEY = "mediafree:migrated";
const RECENT_LIMIT = 12;

function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

function progressKey(title: string, episode: string): string {
  return `${title}::${episode || ""}`;
}

/** 启动时加载全部数据（在 React 渲染前 await 一次） */
export async function hydrateStore(): Promise<void> {
  if (hydrated) return;
  if (!isTauri()) {
    loadFromLocalStorage();
    hydrated = true;
    return;
  }
  try {
    const [settings, progress, recent, favorites] = await Promise.all([
      invoke<Record<string, string>>("settings_get_all"),
      invoke<ProgressRow[]>("progress_list"),
      invoke<RecentEntry[]>("recent_list", { limit: 20 }),
      invoke<FavoriteEntry[]>("favorites_list"),
    ]);
    state.settings = settings ?? {};
    state.progress = {};
    for (const row of progress ?? []) {
      state.progress[progressKey(row.title, row.episode)] = row.seconds;
    }
    state.recent = recent ?? [];
    state.favorites = favorites ?? [];
    usingBackend = true;
    await migrateLegacyLocalStorage();
  } catch (error) {
    console.warn("[store] 后端存储不可用，回退到 localStorage", error);
    usingBackend = false;
    loadFromLocalStorage();
  }
  hydrated = true;
}

// ─── 旧版 localStorage 兜底与迁移 ───────────────────────────────────────────

function loadFromLocalStorage() {
  try {
    const recent = JSON.parse(localStorage.getItem(RECENT_KEY) || "[]");
    if (Array.isArray(recent)) state.recent = recent;
    const favorites = JSON.parse(localStorage.getItem(FAVORITES_KEY) || "[]");
    if (Array.isArray(favorites)) state.favorites = favorites;
    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i);
      if (!key || !key.startsWith(PROGRESS_PREFIX)) continue;
      const rest = key.slice(PROGRESS_PREFIX.length);
      const value = Number(localStorage.getItem(key));
      if (Number.isFinite(value) && value > 0) state.progress[rest] = value;
    }
    const tv = localStorage.getItem(TV_KEY);
    if (tv !== null) state.settings["tv_mode"] = tv;
    const autoNext = localStorage.getItem(AUTO_NEXT_KEY);
    if (autoNext !== null) state.settings["auto_next"] = autoNext;
    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i);
      if (key?.startsWith("mediafree:setting:")) {
        state.settings[key.slice("mediafree:setting:".length)] =
          localStorage.getItem(key) || "";
      }
    }
  } catch {
    /* localStorage 不可用时忽略 */
  }
}

/** 首次升级时把旧 localStorage 数据导入 SQLite（只执行一次） */
async function migrateLegacyLocalStorage() {
  try {
    if (localStorage.getItem(MIGRATED_KEY) === "1") return;

    if (state.recent.length === 0) {
      const legacy: RecentEntry[] = JSON.parse(localStorage.getItem(RECENT_KEY) || "[]");
      if (Array.isArray(legacy) && legacy.length > 0) {
        // 从旧到新依次写入，保证最新观看的 watched_at 最大
        for (const entry of [...legacy].reverse()) {
          await invoke("recent_record", {
            title: entry.title,
            poster: entry.poster || "",
            id: entry.id,
            apiUrl: entry.apiUrl,
            sourceName: entry.sourceName || "",
            episode: entry.episode || "",
          });
        }
        state.recent = await invoke<RecentEntry[]>("recent_list", { limit: 20 });
      }
    }

    if (state.favorites.length === 0) {
      const legacy: FavoriteEntry[] = JSON.parse(localStorage.getItem(FAVORITES_KEY) || "[]");
      if (Array.isArray(legacy) && legacy.length > 0) {
        for (const entry of [...legacy].reverse()) {
          await invoke("favorite_add", {
            title: entry.title,
            poster: entry.poster || "",
            id: entry.id,
            apiUrl: entry.apiUrl,
            sourceName: entry.sourceName || "",
          });
        }
        state.favorites = await invoke<FavoriteEntry[]>("favorites_list");
      }
    }

    const legacyTv = localStorage.getItem(TV_KEY);
    if (legacyTv !== null && state.settings["tv_mode"] === undefined) {
      await settingSet("tv_mode", legacyTv);
    }
    const legacyAuto = localStorage.getItem(AUTO_NEXT_KEY);
    if (legacyAuto !== null && state.settings["auto_next"] === undefined) {
      await settingSet("auto_next", legacyAuto);
    }

    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i);
      if (!key || !key.startsWith(PROGRESS_PREFIX)) continue;
      const rest = key.slice(PROGRESS_PREFIX.length);
      if (state.progress[rest] !== undefined) continue;
      const seconds = Number(localStorage.getItem(key));
      const splitAt = rest.indexOf("::");
      if (!Number.isFinite(seconds) || seconds <= 0 || splitAt <= 0) continue;
      await invoke("progress_set", {
        title: rest.slice(0, splitAt),
        episode: rest.slice(splitAt + 2),
        seconds,
      });
    }
    localStorage.setItem(MIGRATED_KEY, "1");
  } catch {
    /* 迁移失败时下次启动重试 */
  }
}

// ─── 设置 ────────────────────────────────────────────────────────────────────

export function getSetting(key: string, fallback: string): string {
  const value = state.settings[key];
  return value === undefined ? fallback : value;
}

export async function settingSet(key: string, value: string): Promise<void> {
  state.settings[key] = value;
  try {
    if (usingBackend) {
      await invoke("setting_set", { key, value });
    } else {
      localStorage.setItem(`mediafree:setting:${key}`, value);
    }
  } catch (error) {
    console.warn("[store] 保存设置失败", error);
  }
}

export function setSetting(key: string, value: string): void {
  void settingSet(key, value);
}

// ─── 播放进度 ────────────────────────────────────────────────────────────────

/** 每部剧最近一次实际观看的集：跨会话重开时直接落到那一集，而不是第一集 */
function lastEpisodeKey(title: string): string {
  return `last_episode::${title}`;
}

export function rememberLastEpisode(title: string, episode: string): void {
  if (!title || !episode) return;
  const key = lastEpisodeKey(title);
  if (state.settings[key] === episode) return;
  void settingSet(key, episode);
}

/** 取某部剧上次看到的集；没有记录时退回最近观看列表里的集 */
export function getLastEpisode(title: string | undefined): string {
  if (!title) return "";
  const saved = state.settings[lastEpisodeKey(title)];
  if (saved) return saved;
  const hit = state.recent.find(
    (item) => item.title === title && !!item.episode,
  );
  return hit?.episode ?? "";
}

export function getProgress(title: string | undefined, episode: string | undefined): number {
  if (!title) return 0;
  const value = state.progress[progressKey(title, episode || "")];
  return Number.isFinite(value) && value > 0 ? value : 0;
}

export function setProgress(
  title: string | undefined,
  episode: string | undefined,
  seconds: number,
): void {
  if (!title) return;
  const key = progressKey(title, episode || "");
  const value = Math.floor(seconds);
  if (!Number.isFinite(value) || value <= 0) {
    delete state.progress[key];
  } else {
    state.progress[key] = value;
    // 真正看过这一集，才把它记为「续播目标集」
    rememberLastEpisode(title, episode || "");
  }
  if (usingBackend) {
    invoke("progress_set", {
      title,
      episode: episode || "",
      seconds: Number.isFinite(value) && value > 0 ? value : 0,
    }).catch(() => undefined);
  } else {
    try {
      if (value > 0) localStorage.setItem(PROGRESS_PREFIX + key, String(value));
      else localStorage.removeItem(PROGRESS_PREFIX + key);
    } catch {
      /* ignore */
    }
  }
}

export function clearProgress(title: string | undefined, episode: string | undefined): void {
  if (!title) return;
  const key = progressKey(title, episode || "");
  delete state.progress[key];
  if (usingBackend) {
    invoke("progress_clear", { title, episode: episode || "" }).catch(() => undefined);
  } else {
    try {
      localStorage.removeItem(PROGRESS_PREFIX + key);
    } catch {
      /* ignore */
    }
  }
}

// ─── 最近观看 ────────────────────────────────────────────────────────────────

export function readRecent(): RecentEntry[] {
  return state.recent;
}

export function recordRecent(entry: Omit<RecentEntry, "at">): void {
  if (!entry.title) return;
  const rest = state.recent.filter(
    (item) => !(item.apiUrl === entry.apiUrl && item.id === entry.id),
  );
  state.recent = [{ ...entry, at: Date.now() }, ...rest].slice(0, RECENT_LIMIT);
  if (usingBackend) {
    invoke("recent_record", {
      title: entry.title,
      poster: entry.poster || "",
      id: entry.id,
      apiUrl: entry.apiUrl,
      sourceName: entry.sourceName || "",
      episode: entry.episode || "",
    }).catch(() => undefined);
  } else {
    try {
      localStorage.setItem(RECENT_KEY, JSON.stringify(state.recent));
    } catch {
      /* ignore */
    }
  }
}

export function removeRecent(apiUrl: string, id: string): void {
  state.recent = state.recent.filter(
    (item) => !(item.apiUrl === apiUrl && item.id === id),
  );
  if (usingBackend) {
    invoke("recent_remove", { apiUrl, id }).catch(() => undefined);
  } else {
    try {
      localStorage.setItem(RECENT_KEY, JSON.stringify(state.recent));
    } catch {
      /* ignore */
    }
  }
}

// ─── 收藏 ────────────────────────────────────────────────────────────────────

export function readFavorites(): FavoriteEntry[] {
  return state.favorites;
}

export function isFavorite(apiUrl: string, id: string): boolean {
  return state.favorites.some((item) => item.apiUrl === apiUrl && item.id === id);
}

export function addFavorite(entry: Omit<FavoriteEntry, "at">): void {
  if (isFavorite(entry.apiUrl, entry.id)) return;
  state.favorites = [{ ...entry, at: Date.now() }, ...state.favorites];
  if (usingBackend) {
    invoke("favorite_add", {
      title: entry.title,
      poster: entry.poster || "",
      id: entry.id,
      apiUrl: entry.apiUrl,
      sourceName: entry.sourceName || "",
    }).catch(() => undefined);
  } else {
    try {
      localStorage.setItem(FAVORITES_KEY, JSON.stringify(state.favorites));
    } catch {
      /* ignore */
    }
  }
}

export function removeFavorite(apiUrl: string, id: string): void {
  state.favorites = state.favorites.filter(
    (item) => !(item.apiUrl === apiUrl && item.id === id),
  );
  if (usingBackend) {
    invoke("favorite_remove", { apiUrl, id }).catch(() => undefined);
  } else {
    try {
      localStorage.setItem(FAVORITES_KEY, JSON.stringify(state.favorites));
    } catch {
      /* ignore */
    }
  }
}
