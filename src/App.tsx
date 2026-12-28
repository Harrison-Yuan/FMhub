import { useState, useCallback, useEffect, useMemo, useRef } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  searchVideo,
  searchLocal,
  nextSearchId,
  getVideoDetail,
  playbackFallback,
  parkDetail,
  parkVideos,
} from "./lib/api";
import { getLastEpisode, recordRecent } from "./lib/store";
import { isParkSource, parkKey, parkRemoteId, parseParkEpisode } from "./lib/park";
import { toast, ToastContainer } from "./components/Toast";
import { DownloadsPanel } from "./components/DownloadsPanel";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { SearchView } from "./components/SearchView";
import { DetailView } from "./components/DetailView";
import type { VideoItem, VideoDetail, SearchUpdateEvent } from "./types";
import type { PlayerFailureKind } from "./lib/playerDisplay";
import {
  mergeSearchResults,
  groupByTitle,
  sortGroupsByQuery,
  type TitleGroup,
} from "./lib/utils";
import {
  prefersTvMode,
  setTvModePreference,
  syncHandheldAttribute,
  syncTvAttribute,
  useTvModeNavigation,
} from "./lib/tv";
import "./App.css";

const PAGE_SIZE = 20;

/** 候选源的唯一标识：自动换源时用来记录「这一源已经试过」 */
function sourceKeyOf(item: VideoItem) {
  return `${item.source.api_url}|${item.id}`;
}

interface OpenDetailState {
  detail: VideoDetail;
  candidates: VideoItem[];
  activeItem: VideoItem;
  /** 从「继续观看」进入时，指定要播放的集 */
  resumeEpisode?: string;
}

function AppInner() {
  const [query, setQuery] = useState("");
  /** 已提交的搜索词：用来做相关性排序，不受输入框实时编辑影响 */
  const [submitted, setSubmitted] = useState("");
  const [results, setResults] = useState<VideoItem[]>([]);
  const [searching, setSearching] = useState(false);
  const [searched, setSearched] = useState(false);
  const [sourcesTotal, setSourcesTotal] = useState(0);
  const [sourcesResponding, setSourcesResponding] = useState(0);
  const [displayCount, setDisplayCount] = useState(PAGE_SIZE);
  const [detailState, setDetailState] = useState<OpenDetailState | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [playing, setPlaying] = useState<string | null>(null);
  /** 实际播放地址：Apple CMS 源与 playing 相同；插件源需二次解析出真实 HLS 地址 */
  const [videoInfo, setVideoInfo] = useState<{
    src: string;
    referer?: string;
    headers?: Record<string, string>;
  } | null>(null);
  const [videoResolving, setVideoResolving] = useState(false);
  /** 离线兜底：网络无结果时展示本地片库，分页也改走本地 */
  const [localOnly, setLocalOnly] = useState(false);
  /** 当前搜索会话 id：过滤旧会话的增量推送 */
  const activeSearchRef = useRef("");
  const localTotalRef = useRef(0);

  // ── TV 模式：大屏布局 + 方向键焦点导航（遥控器按键与键盘一致）──
  const [tvMode, setTvMode] = useState(() => prefersTvMode());
  useTvModeNavigation(tvMode);
  useEffect(() => {
    syncTvAttribute(tvMode);
  }, [tvMode]);
  // ── 手机形态标记：横竖屏版式、播放器顶栏收起都挂在 data-handheld 上 ──
  useEffect(() => {
    // 转屏与分屏都会改变短边尺寸，只测一次会在旋转后失效
    const sync = () => syncHandheldAttribute();
    sync();
    window.addEventListener("resize", sync);
    window.addEventListener("orientationchange", sync);
    return () => {
      window.removeEventListener("resize", sync);
      window.removeEventListener("orientationchange", sync);
    };
  }, []);
  const toggleTvMode = useCallback(() => {
    setTvMode((prev) => {
      const next = !prev;
      setTvModePreference(next);
      return next;
    });
  }, []);

  // 桌面端调试快捷键：不在输入框内按 T 切换 TV 模式
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
      const target = event.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.tagName === "SELECT")
      ) {
        return;
      }
      if (event.key.toLowerCase() === "t") toggleTvMode();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [toggleTvMode]);

  // ── 按标题聚合：多源同片只展示一张卡，详情里再切换来源 ──
  // 关键词搜索额外按相关性排序：完全匹配的「少帅」排在「少帅的娇妻」前面
  const groups = useMemo(
    () => sortGroupsByQuery(groupByTitle(results), submitted),
    [results, submitted],
  );
  /** 离线兜底展示的分组（不过滤分页，全部展示本地返回的条目） */
  const localGroups = groups;
  const displayedGroups = useMemo(
    () => (localOnly ? localGroups : groups.slice(0, displayCount)),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [groups, displayCount, localOnly, results],
  );
  const hasMore = localOnly
    ? results.length < localTotalRef.current
    : displayCount < groups.length;

  // ── 关键词搜索（主入口） ──
  const doSearch = useCallback(async (q: string) => {
    const keyword = q.trim();
    if (!keyword) return;
    const searchId = nextSearchId();
    activeSearchRef.current = searchId;
    localTotalRef.current = 0;
    setSearching(true);
    setSearched(true);
    setSubmitted(keyword);
    setDisplayCount(PAGE_SIZE);
    setResults([]);
    setLocalOnly(false);

    // 1) 本地片库先出结果（毫秒级，离线也能搜）
    let localPage: { items: VideoItem[]; total: number } = { items: [], total: 0 };
    try {
      localPage = await searchLocal(keyword, 60, 0);
    } catch {
      /* 忽略本地库异常 */
    }
    if (activeSearchRef.current !== searchId) return;
    localTotalRef.current = localPage.total;
    if (localPage.items.length > 0) {
      setResults(localPage.items);
      setSearching(false);
    }

    // 2) 网络搜索：成功则覆盖本地结果；失败/无结果时保留本地缓存
    try {
      const r = await searchVideo(searchId, keyword, undefined, 1);
      if (activeSearchRef.current !== searchId) return;
      setSourcesTotal(r.sources_total);
      setSourcesResponding(r.sources_responding);
      if (r.items.length > 0) {
        setResults(r.items);
        setLocalOnly(false);
      } else if (localPage.items.length > 0) {
        setLocalOnly(true);
        toast("数据源暂无结果，已显示本地缓存内容", "info");
      } else {
        setResults([]);
        setLocalOnly(false);
      }
    } catch {
      if (activeSearchRef.current !== searchId) return;
      if (localPage.items.length > 0) {
        setResults(localPage.items);
        setLocalOnly(true);
        toast("网络不可用，已显示本地缓存结果", "info");
      } else {
        setResults([]);
        setSourcesTotal(0);
        setSourcesResponding(0);
        toast("搜索失败", "error");
      }
    } finally {
      if (activeSearchRef.current === searchId) setSearching(false);
    }
  }, []);

  const loadMore = useCallback(() => {
    if (localOnly && submitted) {
      // 离线模式：从本地片库继续翻页
      const offset = results.length;
      searchLocal(submitted, PAGE_SIZE, offset)
        .then((page) => {
          if (page.items.length > 0) {
            setResults((prev) => mergeSearchResults(prev, page.items));
          }
        })
        .catch(() => undefined);
      return;
    }
    setDisplayCount((prev) => prev + PAGE_SIZE);
  }, [localOnly, submitted, results.length]);

  // ── 取详情：插件源走 park 专用命令，采集源走 Apple CMS 详情接口 ──
  const loadDetail = useCallback(async (item: VideoItem) => {
    if (isParkSource(item.source.api_url)) {
      return parkDetail(
        parkKey(item.source.api_url),
        parkRemoteId(item.id),
      );
    }
    return getVideoDetail(item.source.name, item.source.api_url, item.id);
  }, []);

  // ── 自动换源：当前源的所有播放线路都失败后，接着试下一个候选源 ──
  const detailRef = useRef<OpenDetailState | null>(null);
  detailRef.current = detailState;
  const triedSourcesRef = useRef<Set<string>>(new Set());

  const fallbackToNextSource = useCallback(
    async (episodeLabel: string, failure?: PlayerFailureKind) => {
      const state = detailRef.current;
      if (!state) return false;
      const tried = Array.from(triedSourcesRef.current);
      triedSourcesRef.current.add(sourceKeyOf(state.activeItem));
      if (!tried.includes(sourceKeyOf(state.activeItem))) {
        tried.push(sourceKeyOf(state.activeItem));
      }

      try {
        const outcome = await playbackFallback(
          state.candidates,
          tried,
          episodeLabel,
          2,
          failure,
        );
        triedSourcesRef.current = new Set(outcome.tried);
        if (outcome.active && outcome.detail) {
          setPlaying(null);
          setVideoInfo(null);
          setDetailState({
            detail: outcome.detail,
            candidates: state.candidates,
            activeItem: outcome.active,
            // 换源后回到同一集（按标签 / 集数匹配，由 core 计算）
            resumeEpisode: outcome.resumeEpisode ?? episodeLabel,
          });
          toast(`该源不可用，已自动切到「${outcome.active.source.name}」`, "info");
          return true;
        }
      } catch {
        /* 全部失败时走下方统一提示 */
      }
      toast("所有来源都试过一遍仍无法播放，可稍后重试", "error");
      return false;
    },
    [],
  );

  // ── 打开详情：主窗口内切换，不再新开窗口 ──
  // 首选可用源（由 core 的播放策略按候选顺序探测）；该源失效时自动尝试下一个
  const openDetail = useCallback(
    async (group: TitleGroup, resumeEpisode?: string) => {
      if (group.candidates.length === 0) return;
      setDetailLoading(true);
      setPlaying(null);
      setVideoInfo(null);
      triedSourcesRef.current = new Set();
      // 没有显式指定集时（普通点卡片进来），落到上次真正看过的那一集
      const target = resumeEpisode || getLastEpisode(group.title);

      try {
        const outcome = await playbackFallback(
          group.candidates,
          [],
          target,
          3,
        );
        triedSourcesRef.current = new Set(outcome.tried);
        if (outcome.active && outcome.detail) {
          setDetailState({
            detail: outcome.detail,
            candidates: group.candidates,
            activeItem: outcome.active,
            resumeEpisode: outcome.resumeEpisode ?? (target || undefined),
          });
        } else {
          toast("所有来源都暂时不可用，请稍后重试或换个片源", "error");
        }
      } catch {
        toast("所有来源都暂时不可用，请稍后重试或换个片源", "error");
      } finally {
        setDetailLoading(false);
      }
    },
    [],
  );

  // ── 在详情内切换来源：重新拉取该源详情，保留其余候选 ──
  const switchSource = useCallback(
    async (item: VideoItem) => {
      setDetailLoading(true);
      // 用户手动指定来源，尝试记录随之作废
      triedSourcesRef.current = new Set([sourceKeyOf(item)]);
      try {
        const detail = await loadDetail(item);
        setPlaying(null);
        setVideoInfo(null);
        setDetailState((prev) =>
          prev
            ? { ...prev, detail, activeItem: item, resumeEpisode: undefined }
            : prev,
        );
      } catch {
        toast("该来源暂无可用剧集，换一个源试试", "error");
      } finally {
        setDetailLoading(false);
      }
    },
    [loadDetail],
  );

  const closeDetail = useCallback(() => {
    setDetailState(null);
    setPlaying(null);
    setVideoInfo(null);
    triedSourcesRef.current = new Set();
  }, []);

  // ── 播放：插件源的剧集是 park:// 标记，需再解析一次拿到真实 HLS 与鉴权头 ──
  const handlePlay = useCallback(
    async (url: string, episodeLabel: string) => {
      setPlaying(url);
      if (detailState) {
        recordRecent({
          title: detailState.detail.title,
          poster: detailState.detail.poster,
          id: detailState.activeItem.id,
          apiUrl: detailState.activeItem.source.api_url,
          sourceName: detailState.activeItem.source.name,
          episode: episodeLabel,
        });
      }

      const target = parseParkEpisode(url);
      if (!target) {
        // 采集源：剧集地址即可播放
        setVideoInfo({ src: url });
        setVideoResolving(false);
        return;
      }

      setVideoInfo(null);
      setVideoResolving(true);
      try {
        const list = await parkVideos(
          target.key,
          target.remoteId,
          target.episodeId,
        );
        const chosen = list.find((v) => v.preferred) ?? list[0];
        if (!chosen?.url) throw new Error("未解析到播放地址");
        const headers = (chosen.headers ?? {}) as Record<string, string>;
        const referer =
          headers["Referer"] ||
          headers["referer"] ||
          `https://${new URL(chosen.url).hostname}/`;
        const extra: Record<string, string> = {};
        for (const [name, value] of Object.entries(headers)) {
          if (name.toLowerCase() !== "referer") extra[name] = value;
        }
        setVideoInfo({ src: chosen.url, referer, headers: extra });
      } catch {
        // 解析不到地址同样视为播放失败，自动继续尝试下一个来源
        await fallbackToNextSource(episodeLabel);
      } finally {
        setVideoResolving(false);
      }
    },
    [detailState, fallbackToNextSource],
  );

  // ── 快捷键：Esc 直接返回列表 ──
  // 全屏场景由 VideoPlayer 在捕获阶段优先处理（退出全屏并拦截本次按键）；
  // 这里不再用 Esc 关闭播放器本身，避免反复销毁/重建播放器带来的重载与卡顿。
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (detailState) closeDetail();
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [detailState, closeDetail]);

  // ── 监听搜索结果增量推送：只接收当前会话的事件 ──
  useEffect(() => {
    const unlisten = listen<SearchUpdateEvent>("search-update", (event) => {
      const { items: newItems, sources_responding: sr, search_id } = event.payload;
      if (search_id && search_id !== activeSearchRef.current) return;
      setResults((prev) => mergeSearchResults(prev, newItems));
      setSourcesResponding((prev) => Math.max(prev, sr));
    });
    return () => {
      unlisten.then((fn) => fn());
    };
  }, []);

  const handleHome = useCallback(() => {
    setQuery("");
    setSubmitted("");
    setResults([]);
    setSearched(false);
    setSearching(false);
    setLocalOnly(false);
    activeSearchRef.current = "";
    setDisplayCount(PAGE_SIZE);
  }, []);

  return (
    <>
      {/*
        列表视图常驻：进详情只做隐藏而不卸载。
        用 visibility 而非 display，是为了保住滚动位置；
        返回时所在分类、二级筛选、已加载内容与浏览进度都还在，
        不会每次都被弹回首页重新一遍遍加载。
      */}
      <div
        style={
          detailState
            ? {
                position: "fixed",
                inset: 0,
                visibility: "hidden",
                pointerEvents: "none",
              }
            : undefined
        }
      >
        <SearchView
          query={query}
          onQueryChange={setQuery}
          onSearch={doSearch}
          onHome={handleHome}
          searching={searching}
          searched={searched}
          groups={displayedGroups}
          groupCount={groups.length}
          sourcesTotal={sourcesTotal}
          sourcesResponding={sourcesResponding}
          onSelectGroup={openDetail}
          loadMore={loadMore}
          hasMore={hasMore}
          paused={!!detailState}
          tvMode={tvMode}
          onToggleTv={toggleTvMode}
        />
      </div>

      {detailState && (
        <div
          className="fixed inset-0 z-30 animate-fade-in"
          style={{ background: "var(--background)" }}
        >
          <DetailView
            key={`${detailState.activeItem.source.api_url}|${detailState.activeItem.id}`}
            detail={detailState.detail}
            playing={playing}
            videoUrl={videoInfo?.src ?? null}
            videoReferer={videoInfo?.referer}
            videoHeaders={videoInfo?.headers}
            videoResolving={videoResolving}
            candidates={detailState.candidates}
            activeItem={detailState.activeItem}
            resumeEpisode={detailState.resumeEpisode}
            switching={detailLoading}
            onPlay={handlePlay}
            onSwitchSource={switchSource}
            onFallbackSource={fallbackToNextSource}
            onBack={closeDetail}
          />
        </div>
      )}

      {/* 详情加载占位：叠加在原列表之上，不再整屏替换 */}
      {detailLoading && !detailState && (
        <div
          className="fixed inset-0 z-40 flex flex-col items-center justify-center gap-3"
          style={{ background: "rgba(0,0,0,0.28)", backdropFilter: "blur(3px)" }}
        >
          <div
            className="h-8 w-8 animate-spin rounded-full border-2 border-t-transparent"
            style={{
              borderColor: "var(--border)",
              borderTopColor: "var(--primary)",
            }}
          />
          <span className="text-[13px]" style={{ color: "var(--text-tertiary)" }}>
            加载详情中...
          </span>
        </div>
      )}

      <DownloadsPanel />
      <ToastContainer />
    </>
  );
}

export default function App() {
  return (
    <ErrorBoundary>
      <AppInner />
    </ErrorBoundary>
  );
}
