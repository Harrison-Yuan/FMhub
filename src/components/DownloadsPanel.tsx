import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  downloadClear,
  downloadControl,
  downloadExport,
  downloadList,
  downloadRemove,
  type DownloadSnapshot,
  type DownloadTask,
} from "../lib/api";
import { fmtBytes } from "../lib/format";
import { toast } from "./Toast";

type DownloadOp = "pause" | "resume" | "cancel" | "remove" | "export";

const ACTION_LABEL: Record<DownloadOp, string> = {
  pause: "暂停",
  resume: "继续",
  cancel: "取消",
  remove: "删除",
  export: "导出",
};

const STATE_LABEL: Record<DownloadTask["state"], string> = {
  queued: "排队中",
  running: "下载中",
  paused: "已暂停",
  completed: "已下载",
  failed: "失败",
  cancelled: "已取消",
};

/** 状态机在后端，这里只把「现在能点什么」翻译出来：跑着的能暂停，停着能继续，下完才给导出 */
function actionsOf(task: DownloadTask): DownloadOp[] {
  switch (task.state) {
    case "running":
      return ["pause", "cancel"];
    case "queued":
      return ["cancel"];
    case "paused":
    case "failed":
      return ["resume", "cancel"];
    case "completed":
      return ["export", "remove"];
    default:
      return ["remove"];
  }
}

const cardStyle: React.CSSProperties = {
  background: "rgba(18,18,26,0.92)",
  backdropFilter: "blur(16px)",
  WebkitBackdropFilter: "blur(16px)",
  border: "1px solid rgba(255,255,255,0.12)",
  boxShadow: "0 18px 48px rgba(0,0,0,0.5)",
};

const chipStyle: React.CSSProperties = {
  background: "rgba(18,18,26,0.86)",
  backdropFilter: "blur(14px)",
  WebkitBackdropFilter: "blur(14px)",
  border: "1px solid rgba(255,255,255,0.14)",
  boxShadow: "0 12px 32px rgba(0,0,0,0.45)",
};

/**
 * 离线下载入口：左下角一颗胶囊 + 展开后的队列卡片。
 *
 * 队列状态完全来自后端（`download-update` 事件，挂载时补一次快照），
 * 所以切页面、关详情都不会打断下载；本组件只负责渲染与转发操作，
 * 进度、退避、断点续传一律不在前端重算一遍。
 */
export function DownloadsPanel({ visible = true }: { visible?: boolean }) {
  const [snapshot, setSnapshot] = useState<DownloadSnapshot | null>(null);
  const [open, setOpen] = useState(false);

  useEffect(() => {
    if (!visible) return;
    let alive = true;
    void downloadList().then((value) => {
      if (alive) setSnapshot(value);
    });
    const unlisten = listen<DownloadSnapshot>("download-update", (event) => {
      if (alive) setSnapshot(event.payload);
    });
    return () => {
      alive = false;
      void unlisten.then((stop) => stop());
    };
  }, [visible]);

  const run = useCallback(async (task: DownloadTask, action: DownloadOp) => {
    try {
      if (action === "export") {
        const result = await downloadExport(task.id);
        toast(`已导出到 ${result.path}`, "success");
        return;
      }
      setSnapshot(
        action === "remove"
          ? await downloadRemove(task.id)
          : await downloadControl(task.id, action),
      );
    } catch (error) {
      toast(error instanceof Error ? error.message : String(error), "error");
    }
  }, []);

  const tasks = snapshot?.tasks ?? [];
  if (!visible || tasks.length === 0) return null;

  const summary = snapshot?.summary;
  const active = (summary?.active ?? 0) + (summary?.queued ?? 0);
  const disk = snapshot?.disk ?? null;

  return (
    <>
      {open && (
        <div
          className="downloads-pop fixed bottom-20 left-6 z-[1200] w-[340px] rounded-2xl p-4"
          style={cardStyle}
        >
          <div className="flex items-center justify-between">
            <span className="text-[14px] font-semibold text-white">离线下载</span>
            <button
              type="button"
              className="text-[12px] text-white/60 hover:text-white"
              onClick={() => setOpen(false)}
            >
              收起
            </button>
          </div>
          <div className="mt-1 text-[11px] text-white/50">
            {disk
              ? `磁盘缓存 ${fmtBytes(disk.bytes)} · ${disk.streams} 条流（${disk.completeStreams} 条已下全）`
              : "磁盘缓存未启用"}
          </div>
          <div className="mt-3 flex max-h-[50vh] flex-col gap-2 overflow-y-auto pr-1">
            {tasks.map((task) => (
              <div
                key={task.id}
                className="rounded-xl bg-white/[0.06] p-3"
                style={{ border: "1px solid rgba(255,255,255,0.08)" }}
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="truncate text-[13px] font-medium text-white">
                    {task.title}
                    {task.episode ? ` · ${task.episode}` : ""}
                  </span>
                  <span
                    className="shrink-0 text-[11px]"
                    style={{
                      color:
                        task.state === "failed"
                          ? "#ff9aa2"
                          : task.state === "completed"
                            ? "#7ee2a8"
                            : "rgba(255,255,255,0.55)",
                    }}
                  >
                    {STATE_LABEL[task.state]}
                  </span>
                </div>
                <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-white/10">
                  <div
                    className="h-full rounded-full"
                    style={{
                      width: `${task.percent}%`,
                      background:
                        task.state === "failed"
                          ? "#ff9aa2"
                          : "var(--gradient-hero, #6c8cff)",
                      transition: "width .3s ease",
                    }}
                  />
                </div>
                <div className="mt-1.5 flex items-center justify-between gap-2">
                  <span className="truncate text-[11px] text-white/50">
                    {task.total > 0
                      ? `${fmtBytes(task.done)} / ${fmtBytes(task.total)}（${task.percent}%）`
                      : task.done > 0
                        ? `${fmtBytes(task.done)} · 总长度未知`
                        : "准备中"}
                    {task.state === "failed" && task.retryInMs > 0
                      ? ` · ${Math.ceil(task.retryInMs / 1000)}s 后重试`
                      : ""}
                  </span>
                  <span className="flex shrink-0 items-center gap-1">
                    {actionsOf(task).map((action) => (
                      <button
                        key={action}
                        type="button"
                        className="rounded-md bg-white/10 px-2 py-1 text-[11px] text-white/80 hover:bg-white/20"
                        onClick={() => void run(task, action)}
                      >
                        {ACTION_LABEL[action]}
                      </button>
                    ))}
                  </span>
                </div>
                {task.error && (
                  <div
                    className="mt-1.5 text-[11px] leading-snug"
                    style={{ color: "rgba(255,154,162,0.8)" }}
                  >
                    {task.error}
                  </div>
                )}
              </div>
            ))}
          </div>
          <div className="mt-3 flex items-center justify-between">
            <button
              type="button"
              className="text-[12px] text-white/60 hover:text-white"
              onClick={() => void downloadClear().then(setSnapshot)}
            >
              清掉已结束
            </button>
            <span className="text-[11px] text-white/40">
              已完成 {summary?.completed ?? 0}/{tasks.length}
            </span>
          </div>
        </div>
      )}
      <button
        type="button"
        className="fixed bottom-6 left-6 z-[1200] flex items-center gap-2 rounded-full px-4 py-2 text-[13px] text-white"
        style={chipStyle}
        onClick={() => setOpen((value) => !value)}
        title="离线下载队列：暂停、取消、导出都在这里"
      >
        <span
          className="inline-block h-2 w-2 rounded-full"
          style={{
            background: active > 0 ? "#6c8cff" : "rgba(255,255,255,0.4)",
            boxShadow: active > 0 ? "0 0 8px rgba(108,140,255,0.9)" : "none",
          }}
        />
        {active > 0 ? `下载中 ${active}` : `已下载 ${summary?.completed ?? 0}`}
      </button>
    </>
  );
}
