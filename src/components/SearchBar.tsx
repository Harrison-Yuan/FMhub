import { useEffect, type RefObject } from "react";

interface Props {
  inputRef: RefObject<HTMLInputElement | null>;
  query: string;
  onQueryChange: (q: string) => void;
  onSearch: () => void;
  placeholder?: string;
  /** TV 模式下不自动聚焦，避免方向键被输入框吃掉 */
  autoFocus?: boolean;
}

export function SearchBar({
  inputRef,
  query,
  onQueryChange,
  onSearch,
  placeholder = "搜索电影、剧集、演员...",
  autoFocus = true,
}: Props) {
  // 首屏聚焦一次，打开应用即可直接打字，省掉一次点击
  useEffect(() => {
    if (!autoFocus) return;
    const timer = window.setTimeout(() => inputRef.current?.focus(), 120);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [autoFocus]);

  return (
    <div className="w-full max-w-lg">
      <div className="relative">
        <svg
          className="pointer-events-none absolute left-3.5 top-1/2 h-4 w-4 -translate-y-1/2"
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
        <input
          ref={inputRef}
          type="text"
          value={query}
          onChange={(e) => onQueryChange(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              onSearch();
              return;
            }
            // Esc 清空当前输入（无内容时把焦点让给页面，不冒泡到返回逻辑）
            if (e.key === "Escape") {
              if (query) {
                e.stopPropagation();
                onQueryChange("");
              }
            }
          }}
          placeholder={placeholder}
          className="input-search pr-10"
        />
        {query && (
          <button
            onClick={() => {
              onQueryChange("");
              inputRef.current?.focus();
            }}
            className="absolute right-2.5 top-1/2 flex h-6 w-6 -translate-y-1/2 items-center justify-center rounded-full transition-colors hover:bg-white/10"
            style={{ color: "var(--text-tertiary)" }}
            title="清空（Esc）"
            aria-label="清空搜索"
          >
            <svg
              className="h-3.5 w-3.5"
              fill="none"
              stroke="currentColor"
              viewBox="0 0 24 24"
            >
              <path
                strokeLinecap="round"
                strokeLinejoin="round"
                strokeWidth={2}
                d="M6 18L18 6M6 6l12 12"
              />
            </svg>
          </button>
        )}
      </div>
    </div>
  );
}
