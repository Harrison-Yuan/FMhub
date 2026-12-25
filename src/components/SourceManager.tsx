import { useCallback, useEffect, useState } from "react";
import {
  addSource,
  addTvboxConfig,
  getProxyStats,
  listSources,
  listTvboxConfigs,
  reloadSources,
  removeSource,
  removeTvboxConfig,
  setSourceEnabled,
  setTvboxEnabled,
  sourceHealthReport,
  sourceInspect,
  type HealthSnapshot,
  type HealthVerdict,
  type ProxyStats,
  type SourceRow,
  type TvboxRow,
} from "../lib/api";
import { getSetting, setSetting } from "../lib/store";
import { fmtBytes } from "../lib/format";
import { exportDiagnostics } from "../lib/diag";
import { toast } from "./Toast";

interface Props {
  onClose: () => void;
  /** 源配置变更后通知外层刷新分类 / 首页 */
  onChanged: () => void;
}

const inputClass =
  "w-full rounded-lg px-3 py-2 text-[13px] outline-none transition-all";
const inputStyle: React.CSSProperties = {
  border: "1px solid var(--border)",
  background: "var(--background)",
  color: "var(--foreground)",
};

const VERDICT_LABEL: Record<HealthVerdict, string> = {
  healthy: "正常",
  shaky: "偏慢",
  down: "失效",
  unknown: "未测",
};

const VERDICT_COLOR: Record<HealthVerdict, string> = {
  healthy: "#30d158",
  shaky: "#ff9f0a",
  down: "#ff453a",
  unknown: "#8e8e93",
};

/**
 * 健康徽标。判定、出片率与延迟都来自后端 `fm_media::health` 的快照，
 * 这里只负责翻译成人话 —— 尤其「连得上但没内容」这一档，
 * 光看 HTTP 状态码是看不出来的。
 */
function HealthBadge({ row }: { row?: HealthSnapshot }) {
  if (!row) return null;
  const details = [
    row.ewmaMs != null ? `延迟约 ${row.ewmaMs}ms` : "延迟未测",
    row.yieldRate != null
      ? `出片率 ${Math.round(row.yieldRate * 100)}%（${row.probes} 次）`
      : "暂无出片样本",
    `${row.ok} 成功 / ${row.fail} 失败`,
    row.cooling ? "冷却中，暂不选它" : null,
  ]
    .filter(Boolean)
    .join(" · ");
  return (
    <span
      className="flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-[10px]"
      style={{
        background: `${VERDICT_COLOR[row.verdict]}22`,
        color: VERDICT_COLOR[row.verdict],
      }}
      title={details}
    >
      <span
        className="inline-block h-1.5 w-1.5 rounded-full"
        style={{ background: VERDICT_COLOR[row.verdict] }}
      />
      {VERDICT_LABEL[row.verdict]}
      {row.yieldRate != null && row.yieldRate < 0.35 && (
        <span>{Math.round(row.yieldRate * 100)}%</span>
      )}
    </span>
  );
}

/**
 * 源管理：内置/自定义采集源、TVBox 配置、TLS 策略与诊断日志导出。
 * 所有配置落本地 SQLite，变更后立即失效源缓存，下次搜索生效。
 */
export function SourceManager({ onClose, onChanged }: Props) {
  const [sources, setSources] = useState<SourceRow[]>([]);
  const [tvbox, setTvbox] = useState<TvboxRow[]>([]);
  const [loading, setLoading] = useState(true);
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [tvboxUrl, setTvboxUrl] = useState("");
  const [tlsFallback, setTlsFallback] = useState(
    () => getSetting("allow_insecure_tls", "1") !== "0",
  );
  const [raceLines, setRaceLines] = useState(
    () => getSetting("race_lines", "1") !== "0",
  );
  const [stats, setStats] = useState<ProxyStats | null>(null);
  /** 源健康快照（判定 / 延迟 / 出片率），键为源地址 */
  const [health, setHealth] = useState<Record<string, HealthSnapshot>>({});
  const [diagPath, setDiagPath] = useState("");
  const [busy, setBusy] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      const [s, t, proxy, report] = await Promise.all([
        listSources(),
        listTvboxConfigs(),
        getProxyStats(),
        sourceHealthReport(),
      ]);
      setSources(s);
      setTvbox(t);
      setStats(proxy);
      setHealth(Object.fromEntries(report.map((row) => [row.key, row])));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  /** 执行变更操作，统一处理忙碌态、提示、刷新与上层通知 */
  const run = async (
    key: string,
    action: () => Promise<unknown>,
    success?: string,
  ): Promise<boolean> => {
    if (busy) return false;
    setBusy(key);
    try {
      await action();
      if (success) toast(success, "success");
      await refresh();
      onChanged();
      return true;
    } catch (error) {
      toast(error instanceof Error ? error.message : String(error), "error");
      return false;
    } finally {
      setBusy(null);
    }
  };

  const handleAddSource = async () => {
    if (!name.trim() || !url.trim()) {
      toast("请填写源名称和接口地址", "error");
      return;
    }
    const ok = await run("add-source", () => addSource(name, url), "已添加数据源");
    if (ok) {
      setName("");
      setUrl("");
    }
  };

  const handleAddTvbox = async () => {
    if (!tvboxUrl.trim()) {
      toast("请填写 TVBox 配置地址", "error");
      return;
    }
    const ok = await run("add-tvbox", () => addTvboxConfig(tvboxUrl), "已添加 TVBox 配置");
    if (ok) setTvboxUrl("");
  };

  const handleReload = async () => {
    setBusy("reload");
    try {
      const count = await reloadSources();
      toast(`已重新收集 ${count} 个可用源`, "info");
      await refresh();
      onChanged();
    } catch (error) {
      toast(error instanceof Error ? error.message : String(error), "error");
    } finally {
      setBusy(null);
    }
  };

  /** 主动巡检一轮：结果写进后端健康追踪器，这里只提示并刷新徽标 */
  const handleInspect = async () => {
    setBusy("inspect");
    try {
      const probes = await sourceInspect();
      const alive = probes.filter((probe) => probe.reachable).length;
      const empty = probes.filter(
        (probe) => probe.reachable && !probe.produced,
      ).length;
      toast(
        `巡检 ${probes.length} 个源：${alive} 个可用` +
          (empty > 0 ? `，其中 ${empty} 个连得上但没内容` : ""),
        alive > 0 ? "success" : "error",
      );
      await refresh();
    } catch (error) {
      toast(error instanceof Error ? error.message : String(error), "error");
    } finally {
      setBusy(null);
    }
  };

  const handleTlsChange = (next: boolean) => {
    setTlsFallback(next);
    setSetting("allow_insecure_tls", next ? "1" : "0");
    toast(
      next
        ? "已允许：证书校验失败时回退宽松模式（兼容证书异常的源）"
        : "已启用严格证书校验：证书异常将直接报错",
      "info",
    );
  };

  const handleRaceChange = (next: boolean) => {
    setRaceLines(next);
    setSetting("race_lines", next ? "1" : "0");
    toast(
      next
        ? "已开启多线路竞速：起播后并发探测各线路，失败时优先切到最快的可用线路"
        : "已关闭多线路竞速：失败时按线路列表顺序依次尝试",
      "info",
    );
  };

  const handleExport = async () => {
    try {
      const path = await exportDiagnostics();
      setDiagPath(path);
      toast("诊断日志已导出", "success");
    } catch (error) {
      toast(error instanceof Error ? error.message : String(error), "error");
    }
  };

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
      style={{ background: "rgba(0,0,0,0.55)", backdropFilter: "blur(4px)" }}
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        className="flex max-h-[86vh] w-full max-w-2xl flex-col overflow-hidden rounded-2xl"
        style={{
          background: "var(--card)",
          color: "var(--foreground)",
          border: "1px solid var(--border)",
          boxShadow: "0 24px 60px rgba(0,0,0,0.45)",
        }}
      >
        <div
          className="flex items-center justify-between px-6 py-4"
          style={{ borderBottom: "1px solid var(--border)" }}
        >
          <div>
            <h2 className="text-[17px] font-bold">数据源管理</h2>
            <p className="mt-0.5 text-[12px]" style={{ color: "var(--text-tertiary)" }}>
              添加 Apple CMS 采集接口或 TVBox 配置；停用/删除即时生效
            </p>
          </div>
          <button
            onClick={onClose}
            className="rounded-lg px-3 py-1.5 text-[12.5px] font-medium transition-colors hover:bg-[var(--secondary)]"
            style={{ color: "var(--text-secondary)" }}
          >
            关闭
          </button>
        </div>

        <div className="flex-1 overflow-y-auto px-6 py-4">
          {loading && sources.length === 0 ? (
            <p className="py-8 text-center text-[13px]" style={{ color: "var(--text-tertiary)" }}>
              加载中...
            </p>
          ) : (
            <>
              {/* ── 采集源 ── */}
              <section className="mb-6">
                <div className="mb-2 flex items-center justify-between">
                  <h3 className="text-[13px] font-semibold">采集源（{sources.length}）</h3>
                  <div className="flex items-center gap-2">
                    <button
                      onClick={() => void handleInspect()}
                      disabled={busy !== null}
                      className="rounded-lg px-2.5 py-1 text-[11.5px] font-medium transition-colors hover:bg-[var(--secondary)] disabled:opacity-50"
                      style={{ color: "var(--text-secondary)" }}
                      title="并发受限地试一遍全部启用源：连通性、延迟与「连得上但没内容」都会记进健康档案，搜索结果据此排序"
                    >
                      {busy === "inspect" ? "巡检中..." : "健康巡检"}
                    </button>
                    <button
                      onClick={() => void handleReload()}
                      disabled={busy !== null}
                      className="rounded-lg px-2.5 py-1 text-[11.5px] font-medium transition-colors hover:bg-[var(--secondary)] disabled:opacity-50"
                      style={{ color: "var(--text-secondary)" }}
                      title="重新读取配置并拉取 TVBox 配置中的源"
                    >
                      {busy === "reload" ? "重新收集中..." : "重新发现源"}
                    </button>
                  </div>
                </div>

                <div
                  className="mb-3 rounded-xl"
                  style={{ border: "1px solid var(--border)" }}
                >
                  {sources.map((source) => (
                    <div
                      key={source.url}
                      className="flex items-center gap-3 px-3 py-2"
                      style={{ borderBottom: "1px solid var(--border)" }}
                    >
                      <div className="min-w-0 flex-1">
                        <div className="flex items-center gap-1.5">
                          <span className="truncate text-[13px] font-medium">
                            {source.name}
                          </span>
                          {source.builtin && (
                            <span
                              className="shrink-0 rounded px-1.5 py-0.5 text-[10px]"
                              style={{
                                background: "var(--secondary)",
                                color: "var(--text-tertiary)",
                              }}
                            >
                              内置
                            </span>
                          )}
                          {!source.enabled && (
                            <span
                              className="shrink-0 rounded px-1.5 py-0.5 text-[10px]"
                              style={{
                                background: "rgba(255,149,0,0.16)",
                                color: "#ff9f0a",
                              }}
                            >
                              已停用
                            </span>
                          )}
                          <HealthBadge row={health[source.url]} />
                        </div>
                        <div
                          className="truncate text-[11px]"
                          style={{ color: "var(--text-tertiary)" }}
                          title={source.url}
                        >
                          {source.url}
                        </div>
                      </div>
                      <button
                        disabled={busy !== null}
                        onClick={() =>
                          void run(
                            `toggle-${source.url}`,
                            () => setSourceEnabled(source.url, !source.enabled),
                          )
                        }
                        className="shrink-0 rounded-lg px-2.5 py-1 text-[11.5px] font-medium transition-colors disabled:opacity-50"
                        style={{
                          background: "var(--secondary)",
                          color: "var(--text-secondary)",
                        }}
                      >
                        {source.enabled ? "停用" : "启用"}
                      </button>
                      {!source.builtin && (
                        <button
                          disabled={busy !== null}
                          onClick={() => {
                            if (window.confirm(`确定删除数据源「${source.name}」？`)) {
                              void run(
                                `remove-${source.url}`,
                                () => removeSource(source.url),
                                "已删除数据源",
                              );
                            }
                          }}
                          className="shrink-0 rounded-lg px-2.5 py-1 text-[11.5px] font-medium transition-colors disabled:opacity-50"
                          style={{ color: "#ff453a" }}
                        >
                          删除
                        </button>
                      )}
                    </div>
                  ))}
                </div>

                <div className="flex flex-wrap gap-2">
                  <input
                    value={name}
                    onChange={(event) => setName(event.target.value)}
                    placeholder="源名称（如：某某资源）"
                    className={inputClass}
                    style={{ ...inputStyle, flex: "1 1 140px" }}
                  />
                  <input
                    value={url}
                    onChange={(event) => setUrl(event.target.value)}
                    placeholder="Apple CMS 接口地址（.../api.php/provide/vod）"
                    className={inputClass}
                    style={{ ...inputStyle, flex: "2 1 260px" }}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") void handleAddSource();
                    }}
                  />
                  <button
                    disabled={busy !== null}
                    onClick={() => void handleAddSource()}
                    className="shrink-0 rounded-lg px-4 py-2 text-[12.5px] font-semibold text-white transition-all active:scale-[0.97] disabled:opacity-50"
                    style={{ background: "var(--gradient-hero)" }}
                  >
                    {busy === "add-source" ? "添加中..." : "添加源"}
                  </button>
                </div>
              </section>

              {/* ── TVBox 配置 ── */}
              <section className="mb-6">
                <h3 className="mb-2 text-[13px] font-semibold">
                  TVBox 配置（{tvbox.length}）
                </h3>
                <div
                  className="mb-3 rounded-xl"
                  style={{ border: "1px solid var(--border)" }}
                >
                  {tvbox.length === 0 ? (
                    <p
                      className="px-3 py-3 text-[12px]"
                      style={{ color: "var(--text-tertiary)" }}
                    >
                      暂无配置。添加 TVBox JSON 配置地址后会自动发现其中的采集源。
                    </p>
                  ) : (
                    tvbox.map((config) => (
                      <div
                        key={config.url}
                        className="flex items-center gap-3 px-3 py-2"
                        style={{ borderBottom: "1px solid var(--border)" }}
                      >
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center gap-1.5">
                            <span
                              className="truncate text-[12.5px]"
                              title={config.url}
                            >
                              {config.url}
                            </span>
                            {config.builtin && (
                              <span
                                className="shrink-0 rounded px-1.5 py-0.5 text-[10px]"
                                style={{
                                  background: "var(--secondary)",
                                  color: "var(--text-tertiary)",
                                }}
                              >
                                内置
                              </span>
                            )}
                          </div>
                        </div>
                        <button
                          disabled={busy !== null}
                          onClick={() =>
                            void run(
                              `toggle-tvbox-${config.url}`,
                              () => setTvboxEnabled(config.url, !config.enabled),
                            )
                          }
                          className="shrink-0 rounded-lg px-2.5 py-1 text-[11.5px] font-medium transition-colors disabled:opacity-50"
                          style={{
                            background: "var(--secondary)",
                            color: "var(--text-secondary)",
                          }}
                        >
                          {config.enabled ? "停用" : "启用"}
                        </button>
                        {!config.builtin && (
                          <button
                            disabled={busy !== null}
                            onClick={() =>
                              void run(
                                `remove-tvbox-${config.url}`,
                                () => removeTvboxConfig(config.url),
                                "已删除配置",
                              )
                            }
                            className="shrink-0 rounded-lg px-2.5 py-1 text-[11.5px] font-medium transition-colors disabled:opacity-50"
                            style={{ color: "#ff453a" }}
                          >
                            删除
                          </button>
                        )}
                      </div>
                    ))
                  )}
                </div>
                <div className="flex gap-2">
                  <input
                    value={tvboxUrl}
                    onChange={(event) => setTvboxUrl(event.target.value)}
                    placeholder="TVBox 配置地址（https://.../config.json）"
                    className={inputClass}
                    style={{ ...inputStyle, flex: 1 }}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") void handleAddTvbox();
                    }}
                  />
                  <button
                    disabled={busy !== null}
                    onClick={() => void handleAddTvbox()}
                    className="shrink-0 rounded-lg px-4 py-2 text-[12.5px] font-semibold transition-all active:scale-[0.97] disabled:opacity-50"
                    style={{
                      border: "1px solid var(--border)",
                      color: "var(--foreground)",
                    }}
                  >
                    添加配置
                  </button>
                </div>
              </section>

              {/* ── 网络与诊断 ── */}
              <section>
                <h3 className="mb-2 text-[13px] font-semibold">网络与诊断</h3>
                <label className="mb-3 flex cursor-pointer items-start gap-2.5 rounded-xl px-3 py-2.5" style={{ border: "1px solid var(--border)" }}>
                  <input
                    type="checkbox"
                    checked={tlsFallback}
                    onChange={(event) => handleTlsChange(event.target.checked)}
                    className="mt-0.5"
                  />
                  <span className="text-[12.5px] leading-relaxed">
                    允许证书异常时回退宽松模式
                    <span className="block text-[11px]" style={{ color: "var(--text-tertiary)" }}>
                      默认先用系统证书链严格校验；仅当采集源/CDN 证书配置不规范导致失败时才放宽，并记录日志。关闭后所有请求都必须通过证书校验。
                    </span>
                  </span>
                </label>
                <label className="mb-3 flex cursor-pointer items-start gap-2.5 rounded-xl px-3 py-2.5" style={{ border: "1px solid var(--border)" }}>
                  <input
                    type="checkbox"
                    checked={raceLines}
                    onChange={(event) => handleRaceChange(event.target.checked)}
                    className="mt-0.5"
                  />
                  <span className="text-[12.5px] leading-relaxed">
                    多线路竞速与分块缓存
                    <span className="block text-[11px]" style={{ color: "var(--text-tertiary)" }}>
                      起播后并发探测同一集的其他线路，按实测延迟排序用于自动换线；MP4 直链按 512KB 分块缓存，来回拖动进度不再重复下载。
                    </span>
                  </span>
                </label>
                {stats && stats.port > 0 && (
                  <div
                    className="mb-3 rounded-xl px-3 py-2.5 text-[11.5px] leading-relaxed"
                    style={{
                      border: "1px solid var(--border)",
                      color: "var(--text-secondary)",
                    }}
                  >
                    <div className="flex flex-wrap gap-x-4 gap-y-1">
                      <span>
                        分块缓存 {fmtBytes(stats.blocks.bytes)} / {stats.blocks.blocks} 块（
                        {stats.blocks.files} 个文件）
                      </span>
                      <span>
                        命中 {stats.blocks.hits} · 回源 {stats.blocks.misses}
                      </span>
                      <span>清单/分片缓存 {fmtBytes(stats.whole.bytes)}</span>
                      {stats.disk ? (
                        <span>
                          磁盘缓存 {fmtBytes(stats.disk.bytes)} /{" "}
                          {stats.disk.streams} 条流（{stats.disk.completeStreams}{" "}
                          条已下全）
                        </span>
                      ) : (
                        <span style={{ color: "var(--text-tertiary)" }}>
                          磁盘缓存未启用
                        </span>
                      )}
                    </div>
                    {stats.hosts.length > 0 && (
                      <div
                        className="mt-2 flex flex-wrap gap-1.5"
                        style={{ color: "var(--text-tertiary)" }}
                      >
                        {stats.hosts.slice(0, 6).map((host) => (
                          <span
                            key={host.host}
                            className="rounded px-1.5 py-0.5 text-[10.5px]"
                            style={{
                              background: host.cooling
                                ? "rgba(255,149,0,0.16)"
                                : "var(--secondary)",
                              color: host.cooling ? "#ff9f0a" : "var(--text-secondary)",
                            }}
                            title={`${host.ok} 次成功 / ${host.fail} 次失败`}
                          >
                            {host.host} {host.ewmaMs > 0 ? `${host.ewmaMs}ms` : "—"}
                            {host.cooling ? " · 冷却" : ""}
                          </span>
                        ))}
                      </div>
                    )}
                  </div>
                )}
                <div className="flex flex-wrap items-center gap-3">
                  <button
                    onClick={() => void handleExport()}
                    className="rounded-lg px-3 py-1.5 text-[12px] font-medium transition-colors"
                    style={{
                      border: "1px solid var(--border)",
                      color: "var(--text-secondary)",
                    }}
                  >
                    导出诊断日志
                  </button>
                  {diagPath && (
                    <span
                      className="break-all text-[11px]"
                      style={{ color: "var(--text-tertiary)" }}
                    >
                      已导出：{diagPath}
                    </span>
                  )}
                </div>
              </section>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
