import type { Category } from "../types";

interface Props {
  categories: Category[];
  activeCat: Category | null;
  homeActive: boolean;
  onSelectHome: () => void;
  onSelectCat: (cat: Category) => void;
  /** 是否检测到代理：决定「AI 短剧」入口是否可用 */
  parkEnabled: boolean;
  parkActive: boolean;
  onSelectPark: () => void;
  /** TV 大屏模式开关 */
  tvMode?: boolean;
  onToggleTv?: () => void;
  /** 打开源管理弹窗 */
  onOpenSources?: () => void;
}

const CATEGORY_ICONS: Record<string, string> = {
  电影: "M7 4v16l13-8z",
  电视剧:
    "M9.75 17L9 20l-1 1h8l-1-1-.75-3M3 13h18M5 17h14a2 2 0 002-2V5a2 2 0 00-2-2H5a2 2 0 00-2 2v10a2 2 0 002 2z",
  综艺: "M5 3l14 9-14 9V3z",
  动漫: "M12 2l5.5 9h-11L12 2zm0 4.84L9.17 9h5.66L12 6.84zM12 22c-4.42 0-8-3.58-8-8s3.58-8 8-8 8 3.58 8 8-3.58 8-8 8zm0-2c3.31 0 6-2.69 6-6s-2.69-6-6-6-6 2.69-6 6 2.69 6 6 6z",
  短剧: "M14.752 11.168l-3.197-2.132A1 1 0 0010 9.87v4.263a1 1 0 001.555.832l3.197-2.132a1 1 0 000-1.664z",
};

function iconPath(name: string): string {
  return CATEGORY_ICONS[name] || "M7 4v16l13-8z";
}

function NavIcon({ d }: { d: string }) {
  return (
    <svg
      className="nav-icon"
      fill="none"
      stroke="currentColor"
      viewBox="0 0 24 24"
    >
      <path
        strokeLinecap="round"
        strokeLinejoin="round"
        strokeWidth={1.5}
        d={d}
      />
    </svg>
  );
}

export function SidebarMenu({
  categories,
  activeCat,
  homeActive,
  onSelectHome,
  onSelectCat,
  parkEnabled,
  parkActive,
  onSelectPark,
  tvMode = false,
  onToggleTv,
  onOpenSources,
}: Props) {
  return (
    <aside className="sidebar-shell flex shrink-0 flex-col overflow-hidden">
      {/* 品牌 */}
      <div className="flex items-center gap-2.5 px-4 pb-4 pt-5">
        <img
          src="/app-icon.svg"
          alt="FM"
          className="brand-mark h-7 w-7 rounded-[8px]"
        />
        <span className="brand-text flex items-baseline gap-1.5">
          <b>FM</b>
          <small>Media</small>
        </span>
      </div>

      <nav className="flex-1 overflow-y-auto px-2.5 pb-4">
        <div className="sidebar-label mb-2 px-2.5">导航</div>
        <div className="flex flex-col gap-0.5">
          <button
            onClick={onSelectHome}
            className={`nav-item ${homeActive ? "active" : ""}`}
          >
            <NavIcon d="M3 12l2-2m0 0l7-7 7 7M5 10v10a1 1 0 001 1h3m10-11l2 2m-2-2v10a1 1 0 01-1 1h-3m-6 0a1 1 0 001-1v-4a1 1 0 011-1h2a1 1 0 011 1v4a1 1 0 001 1m-6 0h6" />
            <span>首页</span>
          </button>
        </div>

        <div className="sidebar-divider my-3.5 mx-2.5" />

        <div className="sidebar-label mb-2 px-2.5">分类</div>
        <div className="flex flex-col gap-0.5">
          {categories
            .filter((cat) => cat.type_pid === 0)
            .map((cat) => {
              const isActive = !homeActive && activeCat?.type_id === cat.type_id;
              return (
                <button
                  key={cat.type_id}
                  onClick={() => onSelectCat(cat)}
                  className={`nav-item ${isActive ? "active" : ""}`}
                >
                  <NavIcon d={iconPath(cat.type_name)} />
                  <span>{cat.type_name}</span>
                </button>
              );
            })}
        </div>

        <div className="sidebar-divider my-3.5 mx-2.5" />

        <div className="sidebar-label mb-2 px-2.5">设置</div>
        <div className="flex flex-col gap-0.5">
          <button
            onClick={onOpenSources}
            className="nav-item"
            title="管理采集源与 TVBox 配置"
          >
            <NavIcon d="M4 6h16M4 12h16M4 18h10m3 0l2 2 4-4" />
            <span>源管理</span>
          </button>
        </div>

        <div className="sidebar-divider my-3.5 mx-2.5" />

        <div className="sidebar-label mb-2 px-2.5">插件源</div>
        <div className="flex flex-col gap-0.5">
          <button
            onClick={onSelectPark}
            className={`nav-item ${parkActive ? "active" : ""} ${
              parkEnabled ? "" : "disabled"
            }`}
            title={parkEnabled ? "AI 短剧" : "需开启代理/VPN 后使用"}
          >
            <NavIcon d="M4 5h16a1 1 0 011 1v10a1 1 0 01-1 1H4a1 1 0 01-1-1V6a1 1 0 011-1zm5 15h6m-3-4v4" />
            <span className="flex-1">AI 短剧</span>
            {!parkEnabled && (
              <svg
                className="h-3.5 w-3.5"
                fill="none"
                stroke="currentColor"
                viewBox="0 0 24 24"
                style={{ color: "var(--text-tertiary)" }}
              >
                <path
                  strokeLinecap="round"
                  strokeLinejoin="round"
                  strokeWidth={1.5}
                  d="M12 15v2m-6 4h12a2 2 0 002-2v-6a2 2 0 00-2-2H6a2 2 0 00-2 2v6a2 2 0 002 2zm10-10V7a4 4 0 00-8 0v4h8z"
                />
              </svg>
            )}
          </button>
        </div>
      </nav>

      {/* 底部：TV 模式开关 + 代理状态 */}
      <div className="mt-auto border-t border-[var(--border)] px-3.5 py-3">
        {onToggleTv && (
          <button
            onClick={onToggleTv}
            className={`sidebar-tv-toggle ${tvMode ? "on" : ""}`}
            title="切换 TV 大屏模式（快捷键 T）"
          >
            <svg
              className="h-4 w-4"
              fill="none"
              stroke="currentColor"
              viewBox="0 0 24 24"
            >
              <path
                strokeLinecap="round"
                strokeLinejoin="round"
                strokeWidth={1.6}
                d="M4 5h16a1 1 0 011 1v10a1 1 0 01-1 1H4a1 1 0 01-1-1V6a1 1 0 011-1zm5 15h6m-3-4v4"
              />
            </svg>
            <span>{tvMode ? "退出 TV 模式" : "TV 模式"}</span>
          </button>
        )}
        <div
          className="mt-2.5 flex items-center gap-2 text-[11px]"
          style={{ color: "var(--text-tertiary)" }}
        >
          <span
            className="h-1.5 w-1.5 rounded-full"
            style={{
              background: parkEnabled ? "var(--green)" : "var(--text-tertiary)",
              boxShadow: parkEnabled ? "0 0 0 4px rgba(79,209,165,0.16)" : "none",
            }}
          />
          {parkEnabled ? "代理已连接" : "未检测到代理"}
        </div>
      </div>
    </aside>
  );
}
