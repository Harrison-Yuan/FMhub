// ═══════════════════════════════════════════════════════════════════════════════
// 浏览类视图共享部件
//
// 这些部件原先内联在 SearchView 中，抽取出来供「分类浏览」与「AI 短剧插件源」
// 共用，保证两条路径的卡片样式、加载反馈、空态文案完全一致。
// ═══════════════════════════════════════════════════════════════════════════════

import { posterFallbackStyle, type TitleGroup } from "../lib/utils";
import { ProxiedImg } from "./ProxiedImg";

/** 合并两组结果：同标题合并候选源，新片追加 */
export function mergeGroups(
  existing: TitleGroup[],
  incoming: TitleGroup[],
): TitleGroup[] {
  const map = new Map(existing.map((g) => [g.key, g]));
  for (const group of incoming) {
    const hit = map.get(group.key);
    if (!hit) {
      map.set(group.key, group);
      continue;
    }
    const seen = new Set(
      hit.candidates.map((c) => `${c.source.api_url}|${c.id}`),
    );
    for (const cand of group.candidates) {
      if (!seen.has(`${cand.source.api_url}|${cand.id}`)) {
        hit.candidates.push(cand);
      }
    }
  }
  return Array.from(map.values());
}

export function SectionTitle({
  title,
  hint,
  className = "",
}: {
  title: string;
  hint?: string;
  className?: string;
}) {
  return (
    <div className={`mb-3 flex items-baseline gap-3 ${className}`}>
      <h2
        className="text-[18px] font-bold tracking-tight"
        style={{ color: "var(--foreground)" }}
      >
        {title}
      </h2>
      {hint && (
        <span className="text-[12px]" style={{ color: "var(--text-tertiary)" }}>
          {hint}
        </span>
      )}
    </div>
  );
}

export function SectionHint({ text, extra }: { text: string; extra?: string }) {
  return (
    <div className="mb-4 flex flex-wrap items-center gap-3">
      <span
        className="badge-premium"
        style={{ background: "var(--blue-bg)", color: "var(--blue)" }}
      >
        {text}
      </span>
      {extra && (
        <span className="text-[13px]" style={{ color: "var(--text-tertiary)" }}>
          {extra}
        </span>
      )}
    </div>
  );
}

export function Chip({
  active,
  onClick,
  children,
  title,
}: {
  active: boolean;
  onClick: () => void;
  children: React.ReactNode;
  /** 悬浮说明（如某个短剧源是否需要代理、插件是否加载成功） */
  title?: string;
}) {
  return (
    <button
      onClick={onClick}
      title={title}
      className="tv-chip rounded-full px-3.5 py-1.5 text-[12.5px] font-medium transition-all duration-200 active:scale-[0.97]"
      style={{
        background: active ? "var(--primary)" : "var(--secondary)",
        color: active ? "#fff" : "var(--text-secondary)",
        boxShadow: active ? "0 6px 16px rgba(99,102,241,0.28)" : "none",
      }}
    >
      {children}
    </button>
  );
}

export function SkeletonGrid() {
  return (
    <div className="tv-grid grid grid-cols-2 gap-5 sm:grid-cols-3 lg:grid-cols-4 xl:grid-cols-5">
      {Array.from({ length: 10 }).map((_, i) => (
        <div key={i} className="space-y-3">
          <div
            className="skeleton-shimmer w-full rounded-2xl"
            style={{ aspectRatio: "3/4" }}
          />
          <div className="space-y-2 px-1">
            <div className="skeleton-shimmer h-4 w-3/4 rounded-lg" />
            <div className="skeleton-shimmer h-3 w-1/2 rounded-lg" />
          </div>
        </div>
      ))}
    </div>
  );
}

export function GroupGrid({
  groups,
  onSelect,
}: {
  groups: TitleGroup[];
  onSelect: (group: TitleGroup) => void;
}) {
  return (
    <div className="tv-grid stagger-enter grid grid-cols-2 gap-5 sm:grid-cols-3 lg:grid-cols-4 xl:grid-cols-5">
      {groups.map((group) => (
        <button
          key={group.key}
          onClick={() => onSelect(group)}
          className="group w-full text-left"
          title={
            group.candidates.length > 1
              ? `${group.candidates.length} 个来源可切换`
              : undefined
          }
        >
          <div className="card-result">
            <div
              className="relative overflow-hidden"
              style={{ aspectRatio: "3/4" }}
            >
              <div
                className="absolute inset-0 flex items-center justify-center"
                style={posterFallbackStyle(group.title)}
              >
                <span className="text-4xl font-bold tracking-tight text-white/90">
                  {group.title.charAt(0)}
                </span>
              </div>
              {group.poster && (
                <ProxiedImg
                  src={group.poster}
                  alt={group.title}
                  title={group.title}
                  className="absolute inset-0 h-full w-full object-cover transition-all duration-500 group-hover:scale-105"
                />
              )}
              {/* 多源角标：告诉用户这里还有别的源可切 */}
              {group.candidates.length > 1 && (
                <div className="absolute left-2 top-2 z-10">
                  <span
                    className="rounded-full px-2 py-0.5 text-[11px] font-semibold text-white"
                    style={{
                      background: "rgba(0,0,0,0.55)",
                      backdropFilter: "blur(8px)",
                    }}
                  >
                    {group.candidates.length} 源
                  </span>
                </div>
              )}
              {group.remark && (
                <div className="absolute right-2 top-2 z-10">
                  <span
                    className="rounded-full px-2 py-0.5 text-[11px] font-semibold text-white"
                    style={{
                      background: "rgba(0,0,0,0.5)",
                      backdropFilter: "blur(8px)",
                    }}
                  >
                    {group.remark}
                  </span>
                </div>
              )}
              <div className="absolute inset-0 bg-gradient-to-t from-black/30 via-transparent to-transparent opacity-0 transition-opacity duration-300 group-hover:opacity-100" />
            </div>
            <div className="space-y-1 p-3">
              <p
                className="line-clamp-2 text-[14px] font-semibold leading-snug transition-colors duration-200 group-hover:text-[var(--blue)]"
                style={{ color: "var(--foreground)" }}
              >
                {group.title}
              </p>
              <p
                className="truncate text-[12px]"
                style={{ color: "var(--text-tertiary)" }}
              >
                {[group.year, group.area].filter(Boolean).join(" · ") ||
                  `${group.candidates.length} 个来源`}
              </p>
            </div>
          </div>
        </button>
      ))}
    </div>
  );
}

export const Sentinel = ({
  ref,
  hasMore,
  loaded,
  unit,
}: {
  ref: React.Ref<HTMLDivElement>;
  hasMore: boolean;
  loaded: number;
  unit: string;
}) => (
  <div ref={ref} className="mt-8 flex items-center justify-center pb-12">
    {hasMore ? (
      <div
        className="flex items-center gap-2 text-[12px]"
        style={{ color: "var(--text-tertiary)" }}
      >
        <span
          className="inline-flex h-2 w-2 animate-pulse rounded-full"
          style={{ background: "var(--primary)" }}
        />
        加载更多...
      </div>
    ) : (
      <span className="text-[12px]" style={{ color: "var(--text-tertiary)" }}>
        已显示全部 {loaded} {unit}
      </span>
    )}
  </div>
);

export function EmptyState({
  title,
  hint,
  action,
}: {
  title: string;
  hint: string;
  action?: { label: string; onClick: () => void };
}) {
  return (
    <div className="flex flex-col items-center justify-center py-24">
      <div
        className="mb-5 flex h-14 w-14 items-center justify-center rounded-2xl"
        style={{ background: "var(--secondary)" }}
      >
        <svg
          className="h-6 w-6"
          style={{ color: "var(--text-tertiary)" }}
          fill="none"
          stroke="currentColor"
          viewBox="0 0 24 24"
        >
          <path
            strokeLinecap="round"
            strokeLinejoin="round"
            strokeWidth={1.5}
            d="M21 21l-6-6m2-5a7 7 0 11-14 0 7 7 0 0114 0z"
          />
        </svg>
      </div>
      <p
        className="mb-1 text-lg font-semibold"
        style={{ color: "var(--foreground)" }}
      >
        {title}
      </p>
      <p className="text-[14px]" style={{ color: "var(--text-secondary)" }}>
        {hint}
      </p>
      {action && (
        <button
          onClick={action.onClick}
          className="mt-5 rounded-full px-4 py-2 text-[13px] font-medium text-white transition-transform active:scale-[0.97]"
          style={{ background: "var(--gradient-hero)" }}
        >
          {action.label}
        </button>
      )}
    </div>
  );
}
