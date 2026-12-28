import { useEffect, useMemo, useRef, useState } from "react";
import type { VideoItem } from "../types";
import type { ParkSourceInfo } from "../lib/api";
import { parkFeed, parkSearch } from "../lib/api";
import { groupByTitle, type TitleGroup } from "../lib/utils";
import {
  Chip,
  EmptyState,
  GroupGrid,
  Sentinel,
  SkeletonGrid,
} from "./BrowseParts";

interface Props {
  sources: ParkSourceInfo[];
  loading: boolean;
  failed: boolean;
  onRetry: () => void;
  /** 与其它分类一致：交给 App 打开同一套详情/播放界面 */
  onSelectGroup: (group: TitleGroup, resumeEpisode?: string) => void;
  /** 顶部搜索框在插件源内提交的关键词（空串表示浏览模式） */
  searchQuery: string;
  onClearSearch: () => void;
  /** 详情层打开时暂停后台翻页 */
  paused?: boolean;
}

/** 取插件声明的默认列表 */
function defaultFeedOf(source: ParkSourceInfo): string {
  if (
    source.default_feed &&
    source.feeds.some((f) => f.key === source.default_feed)
  ) {
    return source.default_feed;
  }
  return source.feeds[0]?.key ?? "recommend";
}

/** 解析后端错误（`CODE: message`）为中文提示 */
function errorHint(err: unknown): string {
  const msg = err instanceof Error ? err.message : String(err);
  if (/TIMEOUT/.test(msg)) return "站点响应超时，请稍后重试";
  if (/NETWORK|CONNECTION|DNS/.test(msg)) return "无法通过代理连接站点";
  if (/BLOCKED/.test(msg)) return "站点拒绝了当前访问，可更换节点后重试";
  if (/LOGIN_REQUIRED/.test(msg)) return "该源需要登录，暂不支持";
  return msg || "加载失败";
}

export function ParkView({
  sources,
  loading,
  failed,
  onRetry,
  onSelectGroup,
  searchQuery,
  onClearSearch,
  paused = false,
}: Props) {
  const [sourceKey, setSourceKey] = useState<string | null>(null);
  /** 每个源记住自己的列表选择，切回来不用重新选 */
  const [feedSel, setFeedSel] = useState<Record<string, string>>({});
  const [items, setItems] = useState<VideoItem[]>([]);
  const [listLoading, setListLoading] = useState(false);
  const [listError, setListError] = useState<string | null>(null);
  const [page, setPage] = useState(1);
  const [hasMore, setHasMore] = useState(false);

  const reqRef = useRef(0);
  const sentinelRef = useRef<HTMLDivElement>(null);

  // 默认落在第一个「引擎加载成功」的源上；全部源都列出后，
  // 第一个可能恰好是加载失败的那个，直接取 sources[0] 会看起来像频道坏了
  const source = useMemo(
    () =>
      sources.find((s) => s.key === sourceKey) ??
      sources.find((s) => s.ready) ??
      sources[0] ??
      null,
    [sources, sourceKey],
  );
  const activeFeed = source ? (feedSel[source.key] ?? defaultFeedOf(source)) : "";
  const activeKey = source?.key ?? "";

  const groups = useMemo(() => groupByTitle(items), [items]);
  const searching = searchQuery.trim().length > 0;

  const loadPage = (targetPage: number, reset: boolean) => {
    if (!activeKey) return;
    if (!searching && !activeFeed) return;
    const id = ++reqRef.current;
    if (reset) {
      setItems([]);
      setHasMore(false);
      setPage(1);
    }
    setListError(null);
    setListLoading(true);
    // 搜索态走源内搜索，浏览态走 feed 分页，两者共用同一套卡片与翻页
    const request = searching
      ? parkSearch(activeKey, searchQuery.trim(), targetPage).then((list) => ({
          items: list,
          has_more: list.length >= 20,
        }))
      : parkFeed(activeKey, activeFeed, targetPage);
    request
      .then((res) => {
        if (reqRef.current !== id) return;
        setItems((prev) =>
          reset
            ? res.items
            : (() => {
                const seen = new Set(prev.map((i) => i.id));
                return [...prev, ...res.items.filter((i) => !seen.has(i.id))];
              })(),
        );
        setPage(targetPage);
        setHasMore(res.has_more && res.items.length > 0);
        if (reset && res.items.length === 0) {
          setListError("这个列表暂时没有内容，可换个列表或稍后重试");
        }
      })
      .catch((err) => {
        if (reqRef.current !== id) return;
        setListError(errorHint(err));
        if (!reset) setPage(targetPage - 1);
      })
      .finally(() => {
        if (reqRef.current === id) setListLoading(false);
      });
  };

  // 切源 / 切列表 / 提交搜索：立刻清空并显示骨架，反馈与其他分类一致
  useEffect(() => {
    if (!activeKey) return;
    loadPage(1, true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeKey, activeFeed, searchQuery]);

  // 无限滚动：与分类浏览相同的触底加载
  useEffect(() => {
    const el = sentinelRef.current;
    if (!el || paused || !hasMore || listLoading) return;
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (entry.isIntersecting) loadPage(page + 1, false);
      },
      { rootMargin: "400px" },
    );
    observer.observe(el);
    return () => observer.disconnect();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hasMore, listLoading, page, activeKey, activeFeed, searchQuery, paused]);

  return (
    <section className="px-8 py-4">
      {/* ── 标题行：与分类视图一致的排版 ── */}
      <div className="mb-1 flex items-baseline gap-3">
        <h2
          className="text-[22px] font-bold tracking-tight"
          style={{ color: "var(--foreground)" }}
        >
          {source?.name ?? "短剧"}
        </h2>
        {!listLoading && groups.length > 0 && (
          <span className="text-[13px]" style={{ color: "var(--text-tertiary)" }}>
            {groups.length} 部
          </span>
        )}
        {source && (
          <span
            className="ml-auto shrink-0 text-[12px]"
            style={{ color: "var(--text-tertiary)" }}
          >
            {source.vpn_hint ? "需代理/VPN · 插件源" : "插件源"}
          </span>
        )}
      </div>
      {source?.description && (
        <p
          className="mb-1 mt-1.5 text-[12.5px] leading-relaxed"
          style={{ color: "var(--text-tertiary)" }}
        >
          {source.description}
        </p>
      )}

      {/* ── 源切换 ── */}
      {sources.length > 1 && (
        <div className="mt-3 flex flex-wrap gap-2">
          {sources.map((s) => (
            <Chip
              key={s.key}
              active={s.key === source?.key}
              onClick={() => setSourceKey(s.key)}
              title={
                s.ready
                  ? s.vpn_hint
                    ? `${s.description || s.name}（通常需要代理，未检测到代理；会自动先试直连）`
                    : s.description || s.name
                  : `${s.name}：插件加载失败${s.error ? `（${s.error}）` : ""}`
              }
            >
              {s.name}
              {s.vpn_hint ? " ·需代理" : ""}
              {!s.ready ? " ·不可用" : ""}
            </Chip>
          ))}
        </div>
      )}

      {/* ── 列表切换（等价于分类视图的二级分类 chips）；搜索态隐藏 ── */}
      {source && source.feeds.length > 0 && !searching && (
        <div className="mb-5 mt-3 flex flex-wrap gap-2">
          {source.feeds.map((f) => (
            <Chip
              key={f.key}
              active={f.key === activeFeed}
              onClick={() =>
                setFeedSel((prev) => ({ ...prev, [source.key]: f.key }))
              }
            >
              {f.label}
            </Chip>
          ))}
        </div>
      )}

      {searching && (
        <div
          className="mb-5 mt-3 flex flex-wrap items-center gap-3 text-[13px]"
          style={{ color: "var(--text-secondary)" }}
        >
          <span>
            在「{source?.name}」中搜索 “{searchQuery.trim()}”
          </span>
          <button
            onClick={onClearSearch}
            className="rounded-full px-3 py-1 text-[12px] font-medium"
            style={{ background: "var(--secondary)", color: "var(--text-secondary)" }}
          >
            退出搜索
          </button>
          {source?.key === "hongguo" && (
            <span
              className="w-full text-[12px]"
              style={{ color: "var(--text-tertiary)" }}
            >
              红果官网搜索接口需要浏览器校验：这里在已加载的红果片单里搜索，先浏览几页分类/榜单可扩大范围。
            </span>
          )}
        </div>
      )}

      {/* ── 内容区 ── */}
      {loading || listLoading ? (
        groups.length > 0 ? (
          <>
            <GroupGrid groups={groups} onSelect={onSelectGroup} />
            <div
              className="mt-6 flex items-center justify-center gap-2 text-[12px]"
              style={{ color: "var(--text-tertiary)" }}
            >
              <span
                className="inline-flex h-2 w-2 animate-pulse rounded-full"
                style={{ background: "var(--primary)" }}
              />
              加载中...
            </div>
          </>
        ) : (
          <SkeletonGrid />
        )
      ) : failed || sources.length === 0 ? (
        <EmptyState
          title="暂时没有可用的短剧源"
          hint="请检查网络后重试。黄豆 / 91 / 黄果 / 肉视频通常需要开启代理，红果官网可直连；每个源都优先走证书可信的通道，直连不通或被运营商劫持时自动改走代理。"
          action={{ label: "重试", onClick: onRetry }}
        />
      ) : groups.length > 0 ? (
        <>
          <GroupGrid groups={groups} onSelect={onSelectGroup} />
          <Sentinel
            ref={sentinelRef}
            hasMore={hasMore}
            loaded={groups.length}
            unit="部"
          />
        </>
      ) : (
        <EmptyState
          title={
            listError ??
            (searching ? "没有找到相关结果" : "这个分类暂时没有内容")
          }
          hint={
            searching
              ? "换个片名试试，或退出搜索浏览推荐内容"
              : "换个列表看看，或稍后重试"
          }
          action={
            searching
              ? { label: "退出搜索", onClick: onClearSearch }
              : { label: "重试", onClick: () => loadPage(1, true) }
          }
        />
      )}
    </section>
  );
}
