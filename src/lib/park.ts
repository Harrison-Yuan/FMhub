// ═══════════════════════════════════════════════════════════════════════════════
// Hentai-Park 插件源的前端标识工具
//
// 后端把插件源条目统一编码成下面的格式，前端据此走 park 专用取数路径：
//   source.api_url : park://{key}
//   item.id        : park:{key}:{remoteId}
//   episode.url    : park://{key}/{remoteId}/{episodeId}
// ═══════════════════════════════════════════════════════════════════════════════

export const PARK_SCHEME = "park://";

export function isParkSource(apiUrl: string): boolean {
  return apiUrl.startsWith(PARK_SCHEME);
}

/** park://{key} → key */
export function parkKey(apiUrl: string): string {
  return apiUrl.slice(PARK_SCHEME.length);
}

/** park:{key}:{remoteId} → remoteId */
export function parkRemoteId(id: string): string {
  const idx = id.indexOf(":", id.indexOf(":") + 1);
  return idx >= 0 ? id.slice(idx + 1) : id;
}

/** park://{key}/{remoteId}/{episodeId} → { key, remoteId, episodeId } */
export function parseParkEpisode(
  url: string,
): { key: string; remoteId: string; episodeId: string } | null {
  if (!isParkSource(url)) return null;
  const rest = url.slice(PARK_SCHEME.length);
  const [key, remoteId, episodeId] = rest.split("/");
  if (!key || !remoteId) return null;
  return { key, remoteId, episodeId: episodeId || "1" };
}
