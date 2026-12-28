import { useEffect, useMemo, useRef, useState } from "react";
import type { Category, VideoItem } from "../types";
import { CORE_CATEGORIES } from "../types";
import { fetchCategories, fetchSubcategories, searchCategory, searchVideo, nextSearchId, parkProxyAvailable, parkListSources, type ParkSourceInfo } from "../lib/api";
import {
  formatClock,
  posterFallbackStyle,
  groupByTitle,
  normalizeTitle,
  type TitleGroup,
} from "../lib/utils";
import {
  getProgress,
  readFavorites,
  readRecent,
  removeFavorite,
  removeRecent,
  type FavoriteEntry,
} from "../lib/store";
import { SidebarMenu } from "./SidebarMenu";
import { SearchBar } from "./SearchBar";
import { ProxiedImg } from "./ProxiedImg";
import { ParkView } from "./ParkView";
import { SourceManager } from "./SourceManager";
import {
  Chip,
  EmptyState,
  GroupGrid,
  SectionHint,
  SectionTitle,
  Sentinel,
  SkeletonGrid,
  mergeGroups,
} from "./BrowseParts";

/** 「全部」视图一次并发多少个二级分类：再高会让源站与本地代理互相挤兑成 0 结果 */
const AGG_CONCURRENCY = 4;
/** 分类首屏缓存时长（毫秒） */
const CAT_CACHE_MS = 5 * 60 * 1000;

interface Props {
  query: string;
  onQueryChange: (q: string) => void;
  onSearch: (q: string) => void;
  onHome: () => void;
  searching: boolean;
  searched: boolean;
  groups: TitleGroup[];
  groupCount: number;
  sourcesTotal: number;
  sourcesResponding: number;
  onSelectGroup: (group: TitleGroup, resumeEpisode?: string) => void;
  loadMore: () => void;
  hasMore: boolean;
  /** 详情层打开时为 true：暂停后台翻页，避免在看片时继续拉数据 */
  paused?: boolean;
  /** TV 大屏模式：放大控件并启用方向键导航 */
  tvMode?: boolean;
  onToggleTv?: () => void;
}

/** 左侧固定的核心分类：只保留用户真正会逛的类目，其余交给搜索 */
// 短剧资源与国产剧在各采集源里高度混杂，无法可靠区分，
// 因此不再单列「短剧」，其内容并入电视剧。
const FIXED_CATEGORY_NAMES = ["电影", "电视剧", "综艺", "动漫"];

export function SearchView({
  query,
  onQueryChange,
  onSearch,
  onHome,
  searching,
  searched,
  groups,
  groupCount,
  sourcesTotal,
  sourcesResponding,
  onSelectGroup,
  loadMore,
  hasMore,
  paused = false,
  tvMode = false,
  onToggleTv,
}: Props) {
  const inputRef = useRef<HTMLInputElement>(null);
  const sentinelRef = useRef<HTMLDivElement>(null);
  const catReqId = useRef(0);

  // ── Sidebar ──
  const [categories, setCategories] = useState<Category[]>(CORE_CATEGORIES);
  const [activeCat, setActiveCat] = useState<Category | null>(null);
  const [homeActive, setHomeActive] = useState(true);

  // ── 首页 ──
  const [recent, setRecent] = useState<ReturnType<typeof readRecent>>([]);
  const [favorites, setFavorites] = useState<FavoriteEntry[]>([]);
  /** 源管理弹窗 */
  const [sourceManagerOpen, setSourceManagerOpen] = useState(false);
  const [homeGroups, setHomeGroups] = useState<TitleGroup[]>([]);
  const [homeLoading, setHomeLoading] = useState(true);
  const [homePage, setHomePage] = useState(1);
  const [homeHasMore, setHomeHasMore] = useState(true);

  // ── 分类浏览 ──
  const [subcats, setSubcats] = useState<Array<{ type_name: string }>>([]);
  const [activeSub, setActiveSub] = useState<string | null>(null);
  const [catGroups, setCatGroups] = useState<TitleGroup[]>([]);
  const [catLoading, setCatLoading] = useState(false);
  const [catPage, setCatPage] = useState(1);
  const [catHasMore, setCatHasMore] = useState(true);
  /** 「全部」聚合视图里每个子分类已翻到第几页 */
  const aggPagesRef = useRef<Record<string, number>>({});
  /** 分类首屏短期缓存：切走再回来不该重新变成 0 资源，也不该重新挤兑一次源 */
  const catCacheRef = useRef<Record<string, { at: number; items: VideoItem[]; hasMore: boolean }>>({});

  // ── 短剧频道（插件源）：全部源始终列出，代理状态只用于底部提示与预热时机 ──
  const [parkProxyOk, setParkProxyOk] = useState(false);
  const [parkActive, setParkActive] = useState(false);
  const [parkSources, setParkSources] = useState<ParkSourceInfo[]>([]);
  const [parkLoading, setParkLoading] = useState(false);
  const [parkFailed, setParkFailed] = useState(false);
  /** 插件源内搜索词：与其他分类一致，搜索框在当前视图内生效 */
  const [parkQuery, setParkQuery] = useState("");
  const parkEnabled = parkProxyOk || parkSources.length > 0;

  // ── 固定分类：从后端结果中挑核心 5 类，取不到就用本地兜底 ──
  const refreshCategories = () => {
    fetchCategories()
      .then((list) => {
        const picked: Category[] = [];
        for (const name of FIXED_CATEGORY_NAMES) {
          const hit = list.find(
            (c) => c.type_pid === 0 && c.type_name === name,
          );
          if (hit) picked.push(hit);
        }
        if (picked.length >= 3) setCategories(picked);
      })
      .catch(() => undefined);
  };
  useEffect(() => {
    refreshCategories();
  }, []);

  // ── 短剧源探测：窗口聚焦时复查（代理开关实时生效，只影响状态徽标）──
  useEffect(() => {
    let alive = true;
    const refresh = async () => {
      const ok = await parkProxyAvailable();
      if (!alive) return;
      setParkProxyOk(ok);
      // 后台预热各源引擎（首次调用需初始化 QuickJS）并拿到源列表：
      // 列表不再按代理状态裁剪，开没开代理都能看到全部源
      parkListSources()
        .then((list) => {
          if (!alive) return;
          setParkSources(list);
        })
        .catch(() => undefined);
    };
    refresh();
    const onFocus = () => refresh();
    window.addEventListener("focus", onFocus);
    return () => {
      alive = false;
      window.removeEventListener("focus", onFocus);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ── 首页：最近观看 + 最近更新 ──
  /** 浏览类查询：等所有源都回报，避免只显示最快那个源的内容 */
  const searchBrowse = (page: number) =>
    searchVideo(nextSearchId(), "", undefined, page, undefined, undefined, undefined, true);

  const loadHome = () => {
    setRecent(readRecent());
    setFavorites(readFavorites());
    setHomeLoading(true);
    setHomePage(1);
    setHomeHasMore(true);
    searchBrowse(1)
      .then((result) => {
        setHomeGroups(groupByTitle(result.items));
        setHomeHasMore(result.items.length >= 20);
      })
      .catch(() => setHomeGroups([]))
      .finally(() => setHomeLoading(false));
  };

  useEffect(() => {
    setRecent(readRecent());
    setFavorites(readFavorites());
    // 从详情返回时 App 仍保留搜索结果，无需重复拉首页
    if (!searched) loadHome();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // ── 快捷键：⌘/Ctrl + K 聚焦搜索框 ──
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        inputRef.current?.focus();
        inputRef.current?.select();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const handleHomeClick = () => {
    setHomeActive(true);
    setActiveCat(null);
    setActiveSub(null);
    setParkActive(false);
    setParkQuery("");
    onHome();
    loadHome();
  };

  // ── 短剧频道：全部源始终列出；通道由后端按「直连优先、不通再代理」自动选 ──
  const loadParkSources = async () => {
    setParkLoading(true);
    setParkFailed(false);
    try {
      const list = await parkListSources();
      setParkSources(list);
      setParkFailed(list.length === 0);
    } catch {
      setParkSources([]);
      setParkFailed(true);
    } finally {
      setParkLoading(false);
    }
  };

  const handleParkClick = () => {
    setHomeActive(false);
    setActiveCat(null);
    setActiveSub(null);
    setParkQuery("");
    setParkActive(true);
    onHome();
    // 已预热过就直接用缓存；尚未拿到源时再拉一次
    if (parkSources.length === 0) void loadParkSources();
  };

  // ── 点击分类：按分类名查询（后端翻译成每个源自己的 type_id） ──
  // 多数采集源的一级分类本身不挂片子，只挂在叶子分类下，
  // 所以「全部」= 分批并发各二级分类，并支持继续往下翻页。
  const loadAggregate = async (
    names: string[],
    reset: boolean,
    onBatch?: (items: VideoItem[]) => void,
    isStale?: () => boolean,
  ): Promise<{ items: VideoItem[]; hasMore: boolean }> => {
    if (reset) aggPagesRef.current = {};
    // 同一批并发请求共享一个搜索会话，避免后发请求把先发请求取消掉
    const batchId = nextSearchId();
    const queue = names.slice(0, 10).map((name) => {
      const page = reset ? 1 : (aggPagesRef.current[name] ?? 1) + 1;
      aggPagesRef.current[name] = page;
      return { name, page };
    });
    const all: VideoItem[] = [];
    let hasMore = false;
    // 一次性把 10 个子分类全发出去 = 10 × 8 源并发，源站和本地代理一起被打爆，
    // 谁都挤不进后端的等待窗口，页面就整片 0 资源；限流 + 到一批画一批
    const worker = async () => {
      for (let task = queue.shift(); task && !isStale?.(); task = queue.shift()) {
        const r = await searchCategory(task.name, task.page, true, batchId).catch(() => null);
        const items = r?.items ?? [];
        if (items.length === 0) continue;
        all.push(...items);
        if (items.length >= 20) hasMore = true;
        onBatch?.(items);
      }
    };
    await Promise.all(Array.from({ length: Math.min(AGG_CONCURRENCY, queue.length) }, () => worker()));
    return { items: all, hasMore };
  };

  /**
   * 分类首屏。
   *
   * 先吃短期缓存：切换页面再回来时后端可能正处在源冷却窗口里，重新拉一遍
   * 只会把「上一秒还有内容」的页面刷成 0 资源。
   */
  const loadFirstPage = async (
    catName: string,
    subName: string | null,
    subs: string[],
    isStale: () => boolean,
    paint: (items: VideoItem[]) => void,
  ): Promise<{ items: VideoItem[]; hasMore: boolean } | null> => {
    const key = `${catName}/${subName ?? "全部"}`;
    const hit = catCacheRef.current[key];
    if (hit && Date.now() - hit.at < CAT_CACHE_MS) return hit;
    const collected: VideoItem[] = [];
    let hasMore = false;
    if (subName) {
      const r = await searchCategory(subName, 1, true);
      if (isStale()) return null;
      hasMore = r.items.length >= 20;
      collected.push(...r.items);
    } else if (subs.length > 0) {
      const r = await loadAggregate(subs, true, undefined, isStale);
      if (isStale()) return null;
      hasMore = r.hasMore;
      collected.push(...r.items);
    } else {
      const r = await searchCategory(catName, 1, true);
      if (isStale()) return null;
      hasMore = r.items.length >= 20;
      collected.push(...r.items);
    }
    paint(collected);
    // 只缓存有内容的结果，空结果留着让用户能立刻重试
    if (collected.length > 0) {
      catCacheRef.current[key] = { at: Date.now(), items: collected, hasMore };
    }
    return { items: collected, hasMore };
  };

  const handleCatClick = async (cat: Category) => {
    const reqId = ++catReqId.current;
    setHomeActive(false);
    setParkActive(false);
    setParkQuery("");
    setActiveCat(cat);
    setActiveSub(null);
    setSubcats([]);
    setCatGroups([]);
    setCatLoading(true);
    setCatPage(1);
    setCatHasMore(true);
    aggPagesRef.current = {};
    onHome();

    let subs: Array<{ type_name: string }> = [];
    try {
      subs = await fetchSubcategories(cat.type_name);
    } catch {
      subs = [];
    }
    if (catReqId.current !== reqId) return;
    setSubcats(subs);

    try {
      const r = await loadFirstPage(
        cat.type_name,
        null,
        subs.map((s) => s.type_name),
        () => catReqId.current !== reqId,
        (items) => setCatGroups(groupByTitle(items)),
      );
      if (!r) return;
      setCatGroups(groupByTitle(r.items));
      setCatHasMore(r.hasMore);
    } catch {
      if (catReqId.current === reqId) {
        setCatGroups([]);
        setCatHasMore(false);
      }
    } finally {
      if (catReqId.current === reqId) setCatLoading(false);
    }
  };

  const handleSubClick = async (subName: string | null) => {
    if (!activeCat) return;
    const reqId = ++catReqId.current;
    const catName = activeCat.type_name;
    const names = subcats.map((s) => s.type_name);
    setActiveSub(subName);
    setCatGroups([]);
    setCatLoading(true);
    setCatPage(1);
    setCatHasMore(true);
    aggPagesRef.current = {};
    try {
      const r = await loadFirstPage(
        catName,
        subName,
        names,
        () => catReqId.current !== reqId,
        (items) => setCatGroups(groupByTitle(items)),
      );
      if (!r) return;
      setCatGroups(groupByTitle(r.items));
      setCatHasMore(r.hasMore);
    } catch {
      if (catReqId.current === reqId) {
        setCatGroups([]);
        setCatHasMore(false);
      }
    } finally {
      if (catReqId.current === reqId) setCatLoading(false);
    }
  };

  const loadMoreHome = () => {
    if (homeLoading || !homeHasMore) return;
    const next = homePage + 1;
    setHomePage(next);
    setHomeLoading(true);
    searchBrowse(next)
      .then((r) => {
        setHomeGroups((prev) =>
          mergeGroups(prev, groupByTitle(r.items)),
        );
        setHomeHasMore(r.items.length >= 20);
      })
      .catch(() => setHomeHasMore(false))
      .finally(() => setHomeLoading(false));
  };

  const loadMoreCat = () => {
    if (catLoading || !activeCat || !catHasMore) return;
    setCatLoading(true);

    const names = subcats.map((s) => s.type_name);
    // 「全部」视图：每个子分类各往下翻一页，再合并
    if (!activeSub && names.length > 0) {
      loadAggregate(names, false, (batch) =>
        setCatGroups((prev) => mergeGroups(prev, groupByTitle(batch))),
      )
        .then(({ hasMore }) => setCatHasMore(hasMore))
        .catch(() => setCatHasMore(false))
        .finally(() => setCatLoading(false));
      return;
    }

    const name = activeSub ?? activeCat.type_name;
    const next = catPage + 1;
    setCatPage(next);
    searchCategory(name, next, true)
      .then((r) => {
        setCatGroups((prev) => mergeGroups(prev, groupByTitle(r.items)));
        setCatHasMore(r.items.length >= 20);
      })
      .catch(() => setCatHasMore(false))
      .finally(() => setCatLoading(false));
  };

  // ── 无限滚动 ──
  const view = useMemo<"search" | "home" | "cat" | "park">(() => {
    if (searched || searching) return "search";
    if (parkActive) return "park";
    if (activeCat) return "cat";
    return "home";
  }, [searched, searching, parkActive, activeCat]);

  /** 首页热播精选：按各源播放热度排序的横向榜单条 */
  const hotPicks = useMemo(() => {
    if (homeGroups.length < 8) return [];
    const maxOf = (group: TitleGroup, pick: (c: TitleGroup["candidates"][number]) => number) =>
      Math.max(0, ...group.candidates.map(pick));
    return [...homeGroups]
      .sort(
        (a, b) =>
          maxOf(b, (c) => c.hits || 0) - maxOf(a, (c) => c.hits || 0) ||
          maxOf(b, (c) => c.score || 0) - maxOf(a, (c) => c.score || 0),
      )
      .slice(0, 8);
  }, [homeGroups]);

  useEffect(() => {
    const el = sentinelRef.current;
    if (!el || paused) return;
    const hasMoreForView =
      view === "search" ? hasMore : view === "cat" ? catHasMore : homeHasMore;
    if (!hasMoreForView) return;
    const loader =
      view === "search" ? loadMore : view === "cat" ? loadMoreCat : loadMoreHome;
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (entry.isIntersecting) loader();
      },
      { rootMargin: "400px" },
    );
    observer.observe(el);
    return () => observer.disconnect();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [view, hasMore, catHasMore, homeHasMore, catPage, homePage, paused]);

  /** 从「继续观看 / 收藏」直接打开详情：构造一个最小候选 */
  const openEntry = (entry: {
    title: string;
    poster: string;
    id: string;
    apiUrl: string;
    sourceName: string;
    episode?: string;
  }) => {
    const pseudo: TitleGroup = {
      key: normalizeTitle(entry.title),
      title: entry.title,
      poster: entry.poster,
      year: "",
      area: "",
      remark: "",
      candidates: [
        {
          id: entry.id,
          title: entry.title,
          poster: entry.poster,
          remark: "",
          description: "",
          source: { name: entry.sourceName, api_url: entry.apiUrl },
          episodes: [],
          source_groups: [],
          hits: 0,
          score: 0,
          year: "",
          area: "",
        },
      ],
    };
    onSelectGroup(pseudo, entry.episode || undefined);
  };

  /** 源配置变更后：刷新分类映射，首页视图下重新拉取内容 */
  const handleSourcesChanged = () => {
    refreshCategories();
    if (homeActive && !activeCat && !parkActive && !searched && !searching) {
      loadHome();
    }
  };

  return (
    <div
      className="flex h-screen w-screen overflow-hidden animate-fade-in"
      style={{ background: "var(--background)" }}
    >
      <SidebarMenu
        categories={categories}
        activeCat={activeCat}
        homeActive={homeActive && view === "home"}
        onSelectHome={handleHomeClick}
        onSelectCat={handleCatClick}
        parkEnabled={parkEnabled}
        parkActive={view === "park"}
        onSelectPark={handleParkClick}
        proxyOnline={parkProxyOk}
        tvMode={tvMode}
        onToggleTv={onToggleTv}
        onOpenSources={() => setSourceManagerOpen(true)}
      />

      <main className="flex flex-1 flex-col overflow-hidden">
        {/* ── 顶部：搜索 + 源状态 ── */}
        <div className="tv-header flex items-center gap-4 px-8 pb-2 pt-5">
          <SearchBar
            inputRef={inputRef}
            query={query}
            onQueryChange={onQueryChange}
            autoFocus={!tvMode}
            onSearch={() => {
              // 插件源视图内搜索＝在该源里搜，与其他分类「当前范围内搜索」的直觉一致
              if (view === "park") {
                setParkQuery(query.trim());
                return;
              }
              setParkActive(false);
              onSearch(query);
            }}
          />
          {(searched || searching) && (
            <div
              className="hidden shrink-0 items-center gap-2 text-[12px] sm:flex"
              style={{ color: "var(--text-tertiary)" }}
            >
              <span
                className="inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1"
                style={{ borderColor: "var(--border)" }}
              >
                <span
                  className="h-1.5 w-1.5 rounded-full"
                  style={{
                    background:
                      sourcesResponding > 0 ? "var(--green)" : "var(--red)",
                  }}
                />
                {sourcesResponding}/{sourcesTotal} 源
              </span>
            </div>
          )}
        </div>

        <div className="flex-1 overflow-y-auto">
          {/* ═══ 搜索 ═══ */}
          {view === "search" && (
            <section className="px-8 py-4">
              {searching && (
                <>
                  <SectionHint text="正在搜索全部片源..." />
                  <SkeletonGrid />
                </>
              )}

              {!searching && groups.length > 0 && (
                <>
                  <SectionHint
                    text={`找到 ${groupCount} 部作品`}
                    extra={`来自 ${sourcesResponding}/${sourcesTotal} 个片源${
                      query ? ` · “${query}”` : ""
                    }`}
                  />
                  <GroupGrid groups={groups} onSelect={onSelectGroup} />
                  <Sentinel
                    ref={sentinelRef}
                    hasMore={hasMore}
                    loaded={groups.length}
                    unit="部"
                  />
                </>
              )}

              {!searching && searched && groups.length === 0 && (
                <EmptyState
                  title="没有找到相关结果"
                  hint="换个片名试试，片名越短命中率越高"
                />
              )}
            </section>
          )}

          {/* ═══ 首页 ═══ */}
          {view === "home" && (
            <section className="pb-10">
              {recent.length > 0 && (
                <>
                  <SectionTitle title="继续观看" className="px-8 pt-3" />
                  <div className="scrollbar-none flex gap-4 overflow-x-auto px-8 pb-2">
                    {recent.map((entry) => (
                      <div
                        key={`${entry.apiUrl}-${entry.id}`}
                        role="button"
                        tabIndex={0}
                        onClick={() => openEntry(entry)}
                        onKeyDown={(e) => {
                          if (e.key === "Enter") openEntry(entry);
                        }}
                        className="group tv-recent w-[132px] shrink-0 cursor-pointer text-left"
                      >
                        <div
                          className="relative overflow-hidden rounded-xl"
                          style={{ aspectRatio: "3/4" }}
                        >
                          <div
                            className="absolute inset-0 flex items-center justify-center"
                            style={posterFallbackStyle(entry.title)}
                          >
                            <span className="text-3xl font-bold text-white/90">
                              {entry.title.charAt(0)}
                            </span>
                          </div>
                          {entry.poster && (
                            <ProxiedImg
                              src={entry.poster}
                              alt={entry.title}
                              title={entry.title}
                              className="absolute inset-0 h-full w-full object-cover transition-transform duration-500 group-hover:scale-105"
                            />
                          )}
                          <div className="absolute inset-x-0 bottom-0 bg-gradient-to-t from-black/75 to-transparent px-2 pb-1.5 pt-6">
                            <span className="text-[11px] font-medium text-white/90">
                              {entry.episode || "继续播放"}
                              {(() => {
                                const seconds = getProgress(entry.title, entry.episode);
                                return seconds > 0
                                  ? ` · ${formatClock(seconds)}`
                                  : "";
                              })()}
                            </span>
                          </div>
                          {/* 悬停可移除，不用去设置里清历史 */}
                          <button
                            onClick={(e) => {
                              e.stopPropagation();
                              removeRecent(entry.apiUrl, entry.id);
                              setRecent(readRecent());
                            }}
                            className="absolute right-1.5 top-1.5 flex h-6 w-6 items-center justify-center rounded-full bg-black/55 text-white opacity-0 backdrop-blur-sm transition-opacity duration-200 group-hover:opacity-100 hover:bg-black/75"
                            title="从继续观看移除"
                            aria-label={`移除 ${entry.title}`}
                          >
                            <svg
                              className="h-3 w-3"
                              fill="none"
                              stroke="currentColor"
                              viewBox="0 0 24 24"
                            >
                              <path
                                strokeLinecap="round"
                                strokeLinejoin="round"
                                strokeWidth={2.2}
                                d="M6 18L18 6M6 6l12 12"
                              />
                            </svg>
                          </button>
                        </div>
                        <p
                          className="mt-2 truncate text-[13px] font-medium group-hover:text-[var(--blue)]"
                          style={{ color: "var(--foreground)" }}
                        >
                          {entry.title}
                        </p>
                      </div>
                    ))}
                  </div>
                </>
              )}

              {favorites.length > 0 && (
                <>
                  <SectionTitle title="我的收藏" className="px-8 pt-4" />
                  <div className="scrollbar-none flex gap-4 overflow-x-auto px-8 pb-2">
                    {favorites.map((entry) => (
                      <div
                        key={`${entry.apiUrl}-${entry.id}`}
                        role="button"
                        tabIndex={0}
                        onClick={() => openEntry(entry)}
                        onKeyDown={(e) => {
                          if (e.key === "Enter") openEntry(entry);
                        }}
                        className="group tv-recent w-[132px] shrink-0 cursor-pointer text-left"
                      >
                        <div
                          className="relative overflow-hidden rounded-xl"
                          style={{ aspectRatio: "3/4" }}
                        >
                          <div
                            className="absolute inset-0 flex items-center justify-center"
                            style={posterFallbackStyle(entry.title)}
                          >
                            <span className="text-3xl font-bold text-white/90">
                              {entry.title.charAt(0)}
                            </span>
                          </div>
                          {entry.poster && (
                            <ProxiedImg
                              src={entry.poster}
                              alt={entry.title}
                              title={entry.title}
                              className="absolute inset-0 h-full w-full object-cover transition-transform duration-500 group-hover:scale-105"
                            />
                          )}
                          <button
                            onClick={(e) => {
                              e.stopPropagation();
                              removeFavorite(entry.apiUrl, entry.id);
                              setFavorites(readFavorites());
                            }}
                            className="absolute right-1.5 top-1.5 flex h-6 w-6 items-center justify-center rounded-full bg-black/55 text-white opacity-0 backdrop-blur-sm transition-opacity duration-200 group-hover:opacity-100 hover:bg-black/75"
                            title="取消收藏"
                            aria-label={`取消收藏 ${entry.title}`}
                          >
                            <svg
                              className="h-3 w-3"
                              fill="none"
                              stroke="currentColor"
                              viewBox="0 0 24 24"
                            >
                              <path
                                strokeLinecap="round"
                                strokeLinejoin="round"
                                strokeWidth={2.2}
                                d="M6 18L18 6M6 6l12 12"
                              />
                            </svg>
                          </button>
                        </div>
                        <p
                          className="mt-2 truncate text-[13px] font-medium group-hover:text-[var(--blue)]"
                          style={{ color: "var(--foreground)" }}
                        >
                          {entry.title}
                        </p>
                      </div>
                    ))}
                  </div>
                </>
              )}

              {hotPicks.length > 0 && (
                <>
                  <SectionTitle
                    title="热播精选"
                    hint="按各源播放热度排序"
                    className="px-8 pt-4"
                  />
                  <div className="scrollbar-none flex gap-4 overflow-x-auto px-8 pb-2">
                    {hotPicks.map((group, index) => (
                      <button
                        key={group.key}
                        onClick={() => onSelectGroup(group)}
                        className="group w-[150px] shrink-0 text-left"
                        title={group.title}
                      >
                        <div
                          className="relative overflow-hidden rounded-xl"
                          style={{ aspectRatio: "3/4" }}
                        >
                          <div
                            className="absolute inset-0 flex items-center justify-center"
                            style={posterFallbackStyle(group.title)}
                          >
                            <span className="text-3xl font-bold text-white/90">
                              {group.title.charAt(0)}
                            </span>
                          </div>
                          {group.poster && (
                            <ProxiedImg
                              src={group.poster}
                              alt={group.title}
                              title={group.title}
                              className="absolute inset-0 h-full w-full object-cover transition-transform duration-500 group-hover:scale-105"
                            />
                          )}
                          <span
                            className="absolute left-2 top-2 z-10 flex h-6 min-w-6 items-center justify-center rounded-full px-1.5 text-[12px] font-bold"
                            style={{
                              background:
                                index < 3
                                  ? "var(--gradient-hero)"
                                  : "rgba(0,0,0,0.55)",
                              backdropFilter: "blur(8px)",
                              color: "#fff",
                              boxShadow:
                                index < 3
                                  ? "0 4px 12px rgba(99,102,241,0.35)"
                                  : "none",
                            }}
                          >
                            {index + 1}
                          </span>
                          {group.remark && (
                            <span
                              className="absolute bottom-2 left-2 z-10 rounded-full px-2 py-0.5 text-[10.5px] font-medium text-white"
                              style={{
                                background: "rgba(0,0,0,0.55)",
                                backdropFilter: "blur(8px)",
                              }}
                            >
                              {group.remark}
                            </span>
                          )}
                        </div>
                        <p
                          className="mt-2 truncate text-[13px] font-semibold transition-colors duration-200 group-hover:text-[var(--blue)]"
                          style={{ color: "var(--foreground)" }}
                        >
                          {group.title}
                        </p>
                        <p
                          className="mt-0.5 truncate text-[11.5px]"
                          style={{ color: "var(--text-tertiary)" }}
                        >
                          {[group.year, group.area].filter(Boolean).join(" · ") ||
                            `${group.candidates.length} 个来源`}
                        </p>
                      </button>
                    ))}
                  </div>
                </>
              )}

              <SectionTitle
                title="最近更新"
                hint="按作品聚合，同片多源只显示一次"
                className="px-8 pt-4"
              />
              <div className="px-8">
                {homeLoading && homeGroups.length === 0 ? (
                  <SkeletonGrid />
                ) : homeGroups.length > 0 ? (
                  <>
                    <GroupGrid groups={homeGroups} onSelect={onSelectGroup} />
                    <Sentinel
                      ref={sentinelRef}
                      hasMore={homeHasMore}
                      loaded={homeGroups.length}
                      unit="部"
                    />
                  </>
                ) : (
                  <EmptyState
                    title="暂时没有拉取到内容"
                    hint="检查网络后，点左上角「首页」重试"
                  />
                )}
              </div>
            </section>
          )}

          {/* ═══ 分类 ═══ */}
          {view === "cat" && activeCat && (
            <section className="px-8 py-4">
              <div className="mb-1 flex items-baseline gap-3">
                <h2
                  className="text-[22px] font-bold tracking-tight"
                  style={{ color: "var(--foreground)" }}
                >
                  {activeCat.type_name}
                </h2>
                {!catLoading && (
                  <span
                    className="text-[13px]"
                    style={{ color: "var(--text-tertiary)" }}
                  >
                    {catGroups.length} 部
                  </span>
                )}
              </div>

              {/* 二级分类 chips：唯一保留的依赖筛选 */}
              {subcats.length > 0 && (
                <div className="mb-5 mt-3 flex flex-wrap gap-2">
                  <Chip
                    active={activeSub === null}
                    onClick={() => handleSubClick(null)}
                  >
                    全部
                  </Chip>
                  {subcats.map((sub) => (
                    <Chip
                      key={sub.type_name}
                      active={activeSub === sub.type_name}
                      onClick={() => handleSubClick(sub.type_name)}
                    >
                      {sub.type_name}
                    </Chip>
                  ))}
                </div>
              )}

              {catLoading && catGroups.length === 0 ? (
                <SkeletonGrid />
              ) : catGroups.length > 0 ? (
                <>
                  <GroupGrid groups={catGroups} onSelect={onSelectGroup} />
                  <Sentinel
                    ref={sentinelRef}
                    hasMore={catHasMore}
                    loaded={catGroups.length}
                    unit="部"
                  />
                </>
              ) : (
                <EmptyState
                  title="这个分类暂时没有内容"
                  hint="换个分类看看，或直接搜索片名"
                />
              )}
            </section>
          )}
          {/* ═══ AI 短剧（插件源，需代理）═══ */}
          {view === "park" && (
            <ParkView
              sources={parkSources}
              loading={parkLoading}
              failed={parkFailed}
              onRetry={loadParkSources}
              onSelectGroup={onSelectGroup}
              searchQuery={parkQuery}
              onClearSearch={() => setParkQuery("")}
              paused={paused}
            />
          )}
        </div>
      </main>

      {sourceManagerOpen && (
        <SourceManager
          onClose={() => setSourceManagerOpen(false)}
          onChanged={handleSourcesChanged}
        />
      )}
    </div>
  );
}

// ═══════════════════════════════════════════════════════════════════════
// 子组件（浏览类共享部件见 ./BrowseParts.tsx）
// ═══════════════════════════════════════════════════════════════════════

