import { useCallback, useEffect, useId, useRef, useState } from "react";
import Artplayer from "artplayer";
import type { Option } from "artplayer";
import artplayerPluginDanmuku, { type Danmu } from "artplayer-plugin-danmuku";
import Hls from "hls.js";
import hlsWorkerPath from "hls.js/dist/hls.worker.js?url";
import {
  buildProxyUrl,
  checkProxyMode,
  getProxyInfo,
  pickQualityLevel,
  seriesSkipPlan,
  setKeepAwake,
  type ProxyInfo,
} from "../lib/api";
import { claimTvFocus, isTvMode } from "../lib/tv";
import { clearProgress, getProgress, setProgress } from "../lib/store";
import { diag, exportDiagnostics, safeUrl } from "../lib/diag";
import {
  DANMAKU_DEFAULTS,
  sharpenKernel,
  type DanmakuSettings,
  type PictureMode,
  type PlayerFailureKind,
  type QualityPref,
} from "../lib/playerDisplay";

interface Props {
  url: string;
  referer?: string;
  title?: string;
  episodeLabel?: string;
  playKey?: number;
  /** 需要注入到代理请求的额外头（如 CDN 鉴权） */
  extraHeaders?: Record<string, string>;
  /** 画面铺放模式（由父组件按剧记忆后传入） */
  pictureMode?: PictureMode;
  /** 锐化强度 0–100（只影响播放画面，不改动源文件） */
  sharpen?: number;
  /** 播放时阻止系统休眠 */
  keepAwake?: boolean;
  /** 清晰度偏好（仅对 HLS 多码率生效；compat 固定最低档） */
  quality?: QualityPref;
  /** 按剧片头跳过秒数 */
  introSkip?: number;
  /** 按剧片尾跳过秒数 */
  outroSkip?: number;
  /** 弹幕显示设置 */
  danmaku?: DanmakuSettings;
  /** 已交给悬浮小窗播放：本画面暂停，看门狗与进度写入一并让位 */
  detached?: boolean;
  /** 自增一次 = 按库里的最新进度重新起播（小窗收回主窗口时用） */
  resumeSignal?: number;
  /** 宿主读取当前播放位置（转交小窗时用），由播放器持续刷新 */
  positionRef?: { current: number };
  /** 当前位置之后还缓冲了多少秒，预取窗口按它决定往后进几集 */
  bufferRef?: { current: number };
  /** 播完回调：用于自动连播下一集 */
  onEnded?: () => void;
  /** 播放失败（含首帧超时 / 解码黑屏）：上报失败类型，由上层决定换线路 / 换源 */
  onError?: (reason: PlayerFailureKind) => void;
  /** 用户手动点「重新播放」：上层可重置自动换源的尝试记录 */
  onRetry?: () => void;
}

/** 首帧看门狗：超过该时长仍无画面，视为本线路不可用，提前换源 */
const STALL_TIMEOUT_MS = 12000;

interface DanmuItem {
  text: string;
  mode: number;
  color: string;
  time: number;
}

// macOS 的 WKWebView 不支持浏览器 Fullscreen API（screenfull.request 会失败），
// 因此关掉 Artplayer 的双击全屏，改由 Tauri 窗口全屏接管。
Artplayer.DBCLICK_FULLSCREEN = false;

function isM3u8(url: string) {
  return url.includes(".m3u8");
}

function domain(url: string): string {
  try {
    return new URL(url).origin + "/";
  } catch {
    return "";
  }
}

/**
 * 当前位置之后「连续」缓冲了多少秒。
 *
 * `video.buffered` 是多段区间，只有一路播到那里才算真水位：
 * 跳着缓冲 10 分钟不等于能连播，所以只取覆盖当前点的那一段。
 */
function bufferedAhead(video: HTMLVideoElement): number {
  const at = video.currentTime;
  if (!Number.isFinite(at)) return 0;
  for (let index = 0; index < video.buffered.length; index += 1) {
    const start = video.buffered.start(index);
    const end = video.buffered.end(index);
    if (at >= start - 0.5 && at < end) return Math.max(0, end - at);
  }
  return 0;
}

/** 清晰度选择的本地兜底（后端不可用时使用，规则与 fm-core::quality 一致） */
function pickLevelLocal(
  levels: Array<{ index: number; height: number; bitrate: number }>,
  quality: QualityPref,
): number | null {
  if (levels.length === 0 || quality === "auto") return null;
  if (quality === "compat") {
    const lowest = [...levels].sort(
      (a, b) => a.height - b.height || a.bitrate - b.bitrate,
    )[0];
    return lowest ? lowest.index : null;
  }
  const ceiling =
    quality === "1080p" ? 1080 : quality === "720p" ? 720 : 480;
  const fitting = levels.filter(
    (level) => level.height > 0 && level.height <= ceiling,
  );
  const pool = fitting.length > 0 ? fitting : levels;
  const chosen = [...pool].sort(
    (a, b) => b.height - a.height || b.bitrate - a.bitrate,
  )[0];
  return chosen ? chosen.index : null;
}

/** 从后端加载弹幕数据 */
async function fetchDanmaku(
  title: string,
  episodeLabel: string,
): Promise<DanmuItem[]> {
  try {
    const { invoke } = await import("@tauri-apps/api/core");
    return await invoke<DanmuItem[]>("fetch_danmaku", {
      title,
      episodeLabel: episodeLabel || "",
    });
  } catch {
    return [];
  }
}

export function VideoPlayer({
  url,
  referer,
  title,
  episodeLabel,
  playKey,
  extraHeaders,
  pictureMode = "fit",
  sharpen = 0,
  keepAwake = false,
  quality = "auto",
  introSkip = 0,
  outroSkip = 0,
  danmaku = DANMAKU_DEFAULTS,
  detached = false,
  resumeSignal = 0,
  positionRef,
  bufferRef,
  onEnded,
  onError,
  onRetry,
}: Props) {
  const rootRef = useRef<HTMLDivElement>(null);
  const rawFilterId = useId();
  const sharpenFilterId = `fm-sharpen-${rawFilterId.replace(/:/g, "")}`;
  const containerRef = useRef<HTMLDivElement>(null);
  const artRef = useRef<Artplayer | null>(null);
  const hlsRef = useRef<Hls | null>(null);
  const danmukuRef = useRef<any>(null);
  const titleRef = useRef(title);
  titleRef.current = title;
  const epRef = useRef(episodeLabel);
  epRef.current = episodeLabel;
  // 用 ref 传递回调，避免把它放进 createPlayer 依赖里导致播放器重建
  const onEndedRef = useRef(onEnded);
  onEndedRef.current = onEnded;
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;
  const onRetryRef = useRef(onRetry);
  onRetryRef.current = onRetry;

  // TV 模式：Artplayer 的热键只在 isFocus 为真时生效，而它认的是「鼠标点在播放器上」。
  // 遥控器不会点击，所以聚焦时手动置位；失焦时收回，把按键还给页面导航。
  const setArtFocus = (value: boolean) => {
    const art = artRef.current;
    if (art) (art as unknown as { isFocus: boolean }).isFocus = value;
  };
  const claimPlayerFocus = () => {
    const wrapper = containerRef.current?.closest<HTMLElement>("[data-tv-player]");
    if (!wrapper) return;
    claimTvFocus(wrapper);
    setArtFocus(true);
  };

  const [proxyInfo, setProxyInfo] = useState<ProxyInfo | null>(null);
  const [tunWarning, setTunWarning] = useState(false);
  const [hasError, setHasError] = useState(false);
  // 失败现场（类型 / 耗时 / 画面尺寸 / 地址），直接显示在错误遮罩上
  const [failNote, setFailNote] = useState("");
  // 新建窗口（悬浮小窗）没有任何用户手势，内核可能拦掉 autoplay：
  // "play" = 完全没起播，"unmute" = 已静音起播、等用户点一下开声
  const [gestureMode, setGestureMode] = useState<"play" | "unmute" | null>(
    null,
  );
  const gestureModeRef = useRef<"play" | "unmute" | null>(null);
  gestureModeRef.current = gestureMode;
  const [retryCount, setRetryCount] = useState(0);
  const [diagPath, setDiagPath] = useState("");
  // Artplayer 就绪计数：用于重新应用画面模式 / 挂载氛围画布
  const [playerReady, setPlayerReady] = useState(0);

  const usingHlsRef = useRef(false);
  const nativeFallbackRef = useRef(false);
  const hlsFallbackRef = useRef(false);
  const currentSrcRef = useRef("");
  const activeProgressTargetRef = useRef({ title: "", episode: "" });
  const resumeAtRef = useRef(0);
  const autoplayRef = useRef(true);
  const lastSaveRef = useRef(0);
  const wasPlayingRef = useRef(false);
  const switchingRef = useRef(false);
  const disposedRef = useRef(false);
  const metaHandlerRef = useRef<(() => void) | null>(null);
  const appliedRef = useRef({ url: "", key: -1, retry: -1 });
  // 自动换源判定：每个地址只报一次失败，出画后即停止看门狗
  const firstFrameRef = useRef(false);
  const errorFiredRef = useRef(false);
  const stallTimerRef = useRef(0);
  // 播放中卡顿看门狗：连续多个采样点无数据且进度不前进视为卡死
  const lastObservedRef = useRef({ time: 0, readyState: 0 });
  const stallTicksRef = useRef(0);
  const recoverTriedRef = useRef(false);
  // 起播后的解码健康检查（有声黑屏 / 无渲染帧）
  const decodeCheckTimerRef = useRef(0);
  const decodeCheckFiredRef = useRef(false);
  const decodeCheckRef = useRef<(() => void) | null>(null);
  // 切源起止时间：用于阶段耗时诊断
  const switchStartedAtRef = useRef(0);
  // 画面模式 / 锐化 / 防休眠：用 ref 传给事件回调，避免重建播放器
  const pictureModeRef = useRef(pictureMode);
  pictureModeRef.current = pictureMode;
  const sharpenRef = useRef(sharpen);
  sharpenRef.current = sharpen;
  const keepAwakeRef = useRef(keepAwake);
  keepAwakeRef.current = keepAwake;
  const isPlayingRef = useRef(false);
  const keepAwakeEngagedRef = useRef(false);
  const wakeLockRef = useRef<{ release?: () => Promise<void> } | null>(null);
  // 清晰度偏好 / 片头片尾跳过 / 弹幕设置：用 ref 传给事件与回调
  const qualityRef = useRef(quality);
  qualityRef.current = quality;
  const introSkipRef = useRef(introSkip);
  introSkipRef.current = introSkip;
  const outroSkipRef = useRef(outroSkip);
  outroSkipRef.current = outroSkip;
  const outroAtRef = useRef<number | null>(null);
  const outroTriggeredRef = useRef(false);
  const danmakuSettingsRef = useRef(danmaku);
  danmakuSettingsRef.current = danmaku;
  const danmakuBlockKeyRef = useRef(danmaku.blocklist.join("|"));
  // 悬浮小窗接管中：本画面只保留画面，播控 / 看门狗 / 进度写入都让给小窗
  const detachedRef = useRef(detached);
  detachedRef.current = detached;
  // 接管期间欠着的换源/换集，收回主窗口时补做
  const pendingSwitchRef = useRef(false);

  // 窗口全屏状态（Tauri 窗口全屏，而非浏览器 Fullscreen API）
  const isFullscreenRef = useRef(false);
  const syncFullscreenIconRef = useRef<((fullscreen: boolean) => void) | null>(
    null,
  );
  const unlistenResizeRef = useRef<(() => void) | null>(null);

  /** 切换 Tauri 窗口全屏；失败说明不在 Tauri 环境 */
  const toggleWindowFullscreen = useCallback(async () => {
    try {
      const { getCurrentWindow } = await import("@tauri-apps/api/window");
      const win = getCurrentWindow();
      const next = !(await win.isFullscreen());
      await win.setFullscreen(next);
      isFullscreenRef.current = next;
      syncFullscreenIconRef.current?.(next);
    } catch (e) {
      console.error("[fullscreen] 切换全屏失败:", e);
    }
  }, []);

  // Esc 先退出全屏，且不触发外层的「退出播放/返回列表」
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || !isFullscreenRef.current) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      isFullscreenRef.current = false;
      syncFullscreenIconRef.current?.(false);
      import("@tauri-apps/api/window")
        .then(({ getCurrentWindow }) => getCurrentWindow().setFullscreen(false))
        .catch(() => undefined);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, []);

  // ── 代理端口/令牌 & TUN 检测 ──
  useEffect(() => {
    disposedRef.current = false;
    let alive = true;
    getProxyInfo()
      .then((info) => {
        if (alive) setProxyInfo(info);
      })
      .catch(() => {
        if (alive) setProxyInfo({ port: 0, token: "" });
      });
    checkProxyMode()
      .then((info) => {
        if (alive && info.has_tun) setTunWarning(true);
      })
      .catch(() => undefined);
    return () => {
      alive = false;
    };
  }, []);

  const saveProgress = useCallback((force = false) => {
    if (switchingRef.current) return;
    const art = artRef.current;
    if (!art) return;
    const video = art.video as HTMLVideoElement;
    const target = activeProgressTargetRef.current;
    if (positionRef) positionRef.current = video.currentTime;
    if (bufferRef) bufferRef.current = bufferedAhead(video);
    // 交给小窗播放时进度由小窗写；但显式交接（force）仍要落一次，对方才接得上
    if (detachedRef.current && !force) return;
    if (
      !target.title ||
      !Number.isFinite(video.currentTime) ||
      !Number.isFinite(video.duration)
    ) {
      return;
    }
    const now = Date.now();
    if (!force && now - lastSaveRef.current < 5000) return;
    lastSaveRef.current = now;
    if (video.currentTime > 5 && video.duration - video.currentTime > 10) {
      setProgress(target.title, target.episode, video.currentTime);
    }
  }, [positionRef, bufferRef]);

  const clearMetaHandler = useCallback((video: HTMLVideoElement) => {
    if (metaHandlerRef.current) {
      video.removeEventListener("loadedmetadata", metaHandlerRef.current);
      metaHandlerRef.current = null;
    }
  }, []);

  /**
   * 起播：被 autoplay 策略拦住时先退化成静音起播，再退化成「等一次点击」。
   * 悬浮小窗是新建窗口、没有用户手势，直接 play() 很可能被内核拒绝；
   * 这时不能让它去触发首帧超时，否则报出来的是「所有线路都放不出来」。
   */
  const tryPlay = useCallback((video: HTMLVideoElement) => {
    const start = () => video.play();
    start().catch(() => {
      if (!video.muted) {
        video.muted = true;
        start()
          .then(() => setGestureMode("unmute"))
          .catch(() => {
            video.muted = false;
            setGestureMode("play");
          });
      } else {
        setGestureMode("play");
      }
      window.clearTimeout(stallTimerRef.current);
      diag("player", "autoplay blocked, waiting for a user gesture");
    });
  }, []);

  /**
   * 上报不可恢复的播放失败：同一地址只报一次，
   * 由上层决定「换线路 → 换源」，全部失败时保留错误遮罩供手动重试。
   */
  const reportError = useCallback((reason: PlayerFailureKind = "unknown") => {
    if (disposedRef.current || errorFiredRef.current || detachedRef.current) return;
    errorFiredRef.current = true;
    window.clearTimeout(stallTimerRef.current);
    window.clearTimeout(decodeCheckTimerRef.current);
    const elapsed = switchStartedAtRef.current
      ? Math.round(performance.now() - switchStartedAtRef.current)
      : 0;
    diag(
      "player",
      `reportError(${reason}): line/source fallback elapsed=${elapsed}ms url=${safeUrl(
        currentSrcRef.current,
      )}`,
    );
    // 把失败现场直接显示在遮罩上：小窗与主窗口都能一眼看出是超时还是没画面
    const video = artRef.current?.video as HTMLVideoElement | undefined;
    const dims =
      video && video.videoWidth
        ? `${video.videoWidth}x${video.videoHeight}`
        : "无画面尺寸";
    setFailNote(
      `${reason} · ${(elapsed / 1000).toFixed(1)}s · ${dims} · ${safeUrl(
        currentSrcRef.current,
      )}`,
    );
    setHasError(true);
    onErrorRef.current?.(reason);
  }, []);

  /** 播放期间防休眠：桌面端系统级 + 浏览器 Wake Lock 兜底 */
  const engageKeepAwake = useCallback((on: boolean) => {
    if (!keepAwakeRef.current) {
      if (!keepAwakeEngagedRef.current) return;
      keepAwakeEngagedRef.current = false;
      void setKeepAwake(false);
      const lock = wakeLockRef.current;
      wakeLockRef.current = null;
      try {
        void lock?.release?.();
      } catch {
        /* ignore */
      }
      return;
    }
    if (on === keepAwakeEngagedRef.current) return;
    keepAwakeEngagedRef.current = on;
    void setKeepAwake(on);
    if (on) {
      const nav = navigator as Navigator & {
        wakeLock?: {
          request: (type: "screen") => Promise<{ release?: () => Promise<void> }>;
        };
      };
      Promise.resolve(nav.wakeLock?.request("screen"))
        .then((lock) => {
          wakeLockRef.current = lock ?? null;
        })
        .catch(() => undefined);
    } else {
      const lock = wakeLockRef.current;
      wakeLockRef.current = null;
      try {
        void lock?.release?.();
      } catch {
        /* ignore */
      }
    }
  }, []);

  useEffect(() => {
    if (keepAwake && isPlayingRef.current) engageKeepAwake(true);
    else engageKeepAwake(false);
  }, [keepAwake, engageKeepAwake]);

  useEffect(() => () => engageKeepAwake(false), [engageKeepAwake]);

  /** 把铺放模式与锐化应用到当前 video 元素（只影响显示） */
  const applyPresentation = useCallback(() => {
    const art = artRef.current;
    const video = art?.video as HTMLVideoElement | undefined;
    if (!video) return;
    const mode = pictureModeRef.current;
    video.style.objectFit =
      mode === "cover" ? "cover" : mode === "stretch" ? "fill" : "contain";
    video.style.objectPosition = "center";
    let scale = 1;
    if (mode === "width") {
      const vw = video.videoWidth || 0;
      const vh = video.videoHeight || 0;
      const container = containerRef.current;
      const cw = container?.clientWidth || video.clientWidth || 0;
      const ch = container?.clientHeight || video.clientHeight || 0;
      if (vw > 0 && vh > 0 && cw > 0 && ch > 0) {
        const containerAspect = cw / ch;
        const videoAspect = vw / vh;
        if (containerAspect > videoAspect) scale = containerAspect / videoAspect;
      }
    }
    video.style.transform = scale > 1.001 ? `scale(${scale})` : "";
    video.style.transformOrigin = "center center";
    const strength = sharpenRef.current;
    video.style.filter =
      Number.isFinite(strength) && strength > 0 ? `url(#${sharpenFilterId})` : "";
  }, [sharpenFilterId]);
  const applyPresentationRef = useRef(applyPresentation);
  applyPresentationRef.current = applyPresentation;

  // 画面模式 / 锐化变化或播放器就绪后重新应用；宽高变化时重算「保持宽度」缩放
  useEffect(() => {
    const video = artRef.current?.video as HTMLVideoElement | undefined;
    applyPresentation();
    if (!video) return;
    const onMeta = () => applyPresentation();
    video.addEventListener("loadedmetadata", onMeta);
    video.addEventListener("resize", onMeta);
    const container = containerRef.current;
    let observer: ResizeObserver | undefined;
    if (container && typeof ResizeObserver !== "undefined") {
      observer = new ResizeObserver(onMeta);
      observer.observe(container);
    }
    return () => {
      video.removeEventListener("loadedmetadata", onMeta);
      video.removeEventListener("resize", onMeta);
      observer?.disconnect();
    };
  }, [pictureMode, sharpen, playerReady, applyPresentation]);

  // 氛围铺满：在视频下方绘制一层低分辨率模糊背景（只影响画面，不改动源文件）
  useEffect(() => {
    if (pictureMode !== "ambient" || !playerReady) return;
    const art = artRef.current;
    const video = art?.video as HTMLVideoElement | undefined;
    const container = containerRef.current;
    if (!video || !container) return;
    const canvas = document.createElement("canvas");
    canvas.className = "fm-ambient-canvas";
    canvas.setAttribute("aria-hidden", "true");
    container.insertBefore(canvas, container.firstChild);
    const ctx = canvas.getContext("2d", { alpha: false });
    let stopped = false;
    let frameHandle: number | null = null;
    let timer = 0;
    const cancelFrame = () => {
      window.clearTimeout(timer);
      if (frameHandle !== null) {
        const withFrameCallback = video as HTMLVideoElement & {
          cancelVideoFrameCallback?: (handle: number) => void;
        };
        withFrameCallback.cancelVideoFrameCallback?.(frameHandle);
        frameHandle = null;
      }
    };
    const draw = () => {
      if (stopped || !ctx || video.readyState < 2 || video.videoWidth === 0) return;
      const cw = container.clientWidth;
      const ch = container.clientHeight;
      if (!cw || !ch) return;
      const width = 256;
      const height = Math.max(64, Math.round((width * ch) / cw));
      if (canvas.width !== width || canvas.height !== height) {
        canvas.width = width;
        canvas.height = height;
      }
      try {
        ctx.drawImage(video, 0, 0, width, height);
      } catch (error) {
        // 跨域画面无法绘制到画布：移除背景，主画面保持适应模式
        stopped = true;
        canvas.remove();
        diag(
          "player",
          `ambient fallback: ${error instanceof Error ? error.message : "canvas blocked"}`,
        );
      }
    };
    const tick = () => {
      if (stopped || frameHandle !== null || document.hidden) return;
      if (video.paused || video.ended) return;
      draw();
      if (stopped) return;
      const withFrameCallback = video as HTMLVideoElement & {
        requestVideoFrameCallback?: (cb: () => void) => number;
      };
      if (typeof withFrameCallback.requestVideoFrameCallback === "function") {
        frameHandle = withFrameCallback.requestVideoFrameCallback(() => {
          frameHandle = null;
          tick();
        });
      } else {
        timer = window.setTimeout(tick, 200);
      }
    };
    const onPlay = () => {
      draw();
      tick();
    };
    const onPause = () => cancelFrame();
    const onSeek = () => draw();
    video.addEventListener("play", onPlay);
    video.addEventListener("pause", onPause);
    video.addEventListener("seeked", onSeek);
    video.addEventListener("loadeddata", onSeek);
    draw();
    if (!video.paused && !video.ended) tick();
    return () => {
      stopped = true;
      cancelFrame();
      video.removeEventListener("play", onPlay);
      video.removeEventListener("pause", onPause);
      video.removeEventListener("seeked", onSeek);
      video.removeEventListener("loadeddata", onSeek);
      canvas.remove();
    };
  }, [pictureMode, playerReady, url]);

  /** 按剧片头/片尾跳过后的起播位置与播完判定点（由 fm-core 统一计算） */
  const applyStartPlan = useCallback(
    (video: HTMLVideoElement, resumeAt: number, autoplay: boolean) => {
      outroAtRef.current = null;
      outroTriggeredRef.current = false;
      const run = async () => {
        const duration =
          Number.isFinite(video.duration) && video.duration > 0
            ? video.duration
            : 0;
        const plan = await seriesSkipPlan(
          resumeAt,
          duration,
          introSkipRef.current,
          outroSkipRef.current,
        );
        const seekTo = plan?.seekTo ?? resumeAt;
        if (seekTo > 5 && duration > 0 && seekTo < duration - 5) {
          try {
            video.currentTime = seekTo;
          } catch {
            /* ignore */
          }
        }
        outroAtRef.current = plan?.outroAt ?? null;
        if (autoplay) tryPlay(video);
      };
      if (Number.isFinite(video.duration) && video.duration > 0) {
        void run();
        return;
      }
      // 时长尚未就绪（hls.js 常见）：先按续播位置起播，元数据到达后再补片头跳跃
      if (resumeAt > 5) {
        try {
          video.currentTime = resumeAt;
        } catch {
          /* ignore */
        }
      }
      if (autoplay) tryPlay(video);
      const onMeta = () => {
        video.removeEventListener("loadedmetadata", onMeta);
        const duration =
          Number.isFinite(video.duration) && video.duration > 0
            ? video.duration
            : 0;
        if (duration <= 0) return;
        void seriesSkipPlan(
          resumeAt,
          duration,
          introSkipRef.current,
          outroSkipRef.current,
        ).then((plan) => {
          if (!plan) return;
          if (plan.seekTo > resumeAt + 0.5 && plan.seekTo < duration - 5) {
            try {
              video.currentTime = plan.seekTo;
            } catch {
              /* ignore */
            }
          }
          outroAtRef.current = plan.outroAt;
        });
      };
      video.addEventListener("loadedmetadata", onMeta);
    },
    [tryPlay],
  );

  /** 把清晰度偏好应用到 hls.js（自动 = 交给 ABR；其余固定或封顶到目标档） */
  const applyHlsQuality = useCallback(
    async (hls: Hls, preference: QualityPref) => {
      const levels = (hls.levels ?? []).map((level, index) => ({
        index,
        height: Number(level.height) || 0,
        bitrate: Number(level.bitrate) || 0,
      }));
      if (levels.length === 0) return;
      if (preference === "auto") {
        try {
          hls.autoLevelCapping = -1;
          hls.currentLevel = -1;
        } catch {
          /* ignore */
        }
        return;
      }
      let picked = await pickQualityLevel(levels, preference);
      if (picked === null || picked === undefined) {
        picked = pickLevelLocal(levels, preference);
      }
      if (picked === null || picked < 0 || picked >= levels.length) return;
      try {
        if (preference === "compat") {
          // 兼容档：固定最低档，并封顶 ABR 不往上爬
          hls.autoLevelCapping = picked;
          hls.currentLevel = picked;
        } else {
          hls.autoLevelCapping = -1;
          hls.currentLevel = picked;
        }
      } catch {
        /* ignore */
      }
      diag("player", `quality=${preference} -> level ${picked}`);
    },
    [],
  );

  // 清晰度变化时立即套用到正在播放的 hls 实例
  useEffect(() => {
    const hls = hlsRef.current;
    if (!hls || !usingHlsRef.current) return;
    void applyHlsQuality(hls, quality);
  }, [quality, applyHlsQuality]);

  /** 原生 / 普通 MP4 播放：保留 Range 由代理负责 */
  const playDirect = useCallback(
    (
      video: HTMLVideoElement,
      src: string,
      autoplay: boolean,
      resumeAt: number,
    ) => {
      hlsRef.current?.destroy();
      hlsRef.current = null;
      usingHlsRef.current = false;
      clearMetaHandler(video);

      const onMeta = () => {
        video.removeEventListener("loadedmetadata", onMeta);
        metaHandlerRef.current = null;
        applyStartPlan(video, resumeAt, autoplay);
      };
      metaHandlerRef.current = onMeta;
      video.addEventListener("loadedmetadata", onMeta);
      video.src = src;
      video.load();
    },
    [applyStartPlan, clearMetaHandler],
  );

  const applyQuality = useCallback((art: Artplayer, hls: Hls) => {
    const levels = hls.levels;
    if (!levels || levels.length < 2) {
      try {
        (art.setting as any)?.remove?.("quality");
      } catch {
        /* ignore */
      }
      return;
    }
    const selector = levels.map((level, index) => ({
      html: level.name || `${level.height}p`,
      value: index,
    }));
    const setting = {
      name: "quality",
      html: "清晰度",
      tooltip: selector[hls.currentLevel >= 0 ? hls.currentLevel : 0]?.html || "",
      selector,
      onSelect(item: { html?: string; value?: number }) {
        const byValue = Number(item?.value);
        const index = Number.isFinite(byValue)
          ? byValue
          : selector.findIndex((entry) => entry.html === item?.html);
        if (index >= 0 && index < levels.length) hls.currentLevel = index;
        return item?.html || "";
      },
    };
    try {
      const settingApi = art.setting as any;
      if (typeof settingApi?.update === "function") {
        settingApi.update(setting);
      } else {
        settingApi?.add?.(setting);
      }
    } catch {
      /* ignore */
    }
  }, []);

  /** hls.js 播放：worker + 大缓冲 + 可见性/错误回退 */
  const attachHls = useCallback(
    (
      video: HTMLVideoElement,
      src: string,
      art: Artplayer,
      autoplay: boolean,
      resumeAt: number,
    ) => {
      hlsRef.current?.destroy();
      hlsRef.current = null;
      clearMetaHandler(video);
      resumeAtRef.current = resumeAt;
      autoplayRef.current = autoplay;
      diag("player", `attach hls url=${safeUrl(src)} resume=${resumeAt}`);

      if (!Hls.isSupported()) {
        usingHlsRef.current = false;
        if (video.canPlayType("application/vnd.apple.mpegurl")) {
          diag("player", "hls.js unsupported, use native HLS");
          playDirect(video, src, autoplay, resumeAt);
        } else {
          reportError("decode");
        }
        return;
      }

      usingHlsRef.current = true;
      const config: Record<string, unknown> = {
        enableWorker: true,
        workerPath: hlsWorkerPath,
        lowLatencyMode: false,
        backBufferLength: 60,
        maxBufferLength: 60,
        maxMaxBufferLength: 120,
        maxBufferSize: 60 * 1000 * 1000,
        startLevel: -1,
        capLevelToPlayerSize: true,
        manifestLoadingTimeOut: 15000,
        manifestLoadingMaxRetry: 4,
        levelLoadingTimeOut: 15000,
        levelLoadingMaxRetry: 4,
        fragLoadingTimeOut: 30000,
        fragLoadingMaxRetry: 6,
      };

      const hls = new Hls(config as any);
      hlsRef.current = hls;

      hls.on(Hls.Events.MANIFEST_PARSED, () => {
        applyQuality(art, hls);
        void applyHlsQuality(hls, qualityRef.current);
        const target = resumeAtRef.current;
        resumeAtRef.current = 0;
        applyStartPlan(video, target, autoplayRef.current);
        decodeCheckRef.current?.();
      });

      hls.on(Hls.Events.ERROR, (_event, data) => {
        if (!data.fatal || disposedRef.current) return;
        console.error("[hls.js] fatal:", data);
        diag(
          "hls",
          `fatal type=${String(data.type)} details=${String(data.details)} url=${safeUrl(
            data.url ?? src,
          )}`,
        );
        const typeText = String(data.type).toLowerCase();
        const failure: PlayerFailureKind = typeText.includes("network")
          ? "network"
          : typeText.includes("media")
            ? "decode"
            : typeText.includes("key")
              ? "media"
              : "unknown";
        hls.destroy();
        if (hlsRef.current === hls) hlsRef.current = null;
        usingHlsRef.current = false;

        const nativeOk =
          video.canPlayType("application/vnd.apple.mpegurl") !== "" &&
          !nativeFallbackRef.current;
        if (nativeOk) {
          nativeFallbackRef.current = true;
          hlsFallbackRef.current = true;
          diag("player", "ladder: hls.js -> native HLS");
          const target = activeProgressTargetRef.current;
          playDirect(
            video,
            currentSrcRef.current,
            true,
            getProgress(target.title, target.episode),
          );
        } else {
          reportError(failure);
        }
      });

      hls.attachMedia(video);
      hls.loadSource(src);
    },
    [applyHlsQuality, applyQuality, applyStartPlan, clearMetaHandler, playDirect, reportError],
  );

  /** 创建唯一的 Artplayer 实例（之后只换源，不重建） */
  const createPlayer = useCallback(
    (src: string, isHls: boolean, autoplay: boolean, resumeAt: number) => {
      const container = containerRef.current;
      if (!container) return;
      resumeAtRef.current = resumeAt;
      autoplayRef.current = autoplay;

      const danmakuLoader = async (): Promise<Danmu[]> => {
        const currentTitle = titleRef.current;
        const episode = epRef.current;
        if (!currentTitle) return [];
        const danmu = await fetchDanmaku(currentTitle, episode || "");
        danmu.forEach((item) => (item.mode = 0));
        const blocklist = danmakuSettingsRef.current.blocklist;
        const visibleItems = blocklist.length
          ? danmu.filter(
              (item) =>
                !blocklist.some((word) => item.text.includes(word)),
            )
          : danmu;
        if (visibleItems.length > 0) {
          console.log(`[danmaku] loaded ${visibleItems.length} items for "${currentTitle}"`);
        }
        return visibleItems as Danmu[];
      };
      const danmakuInitial = danmakuSettingsRef.current;

      const option: Option = {
        container,
        url: src,
        type: isHls ? "m3u8" : "",
        lang: "zh-cn",
        theme: "#6366f1",
        volume: 0.7,
        autoplay,
        // 不要开 autoSize：它按视频比例把 .art-video-player 的高度压成百分比，
        // 而播放器只有 margin: 0 auto（仅水平居中），竖屏或非 16:9 容器里
        // 画面会贴着顶部、下方留大片黑边。保持填满容器，让 <video> 自己
        // 用 object-fit: contain 居中留黑边。
        autoSize: false,
        autoMini: true,
        backdrop: true,
        mutex: true,
        hotkey: true,
        pip: true,
        screenshot: true,
        setting: true,
        flip: true,
        playbackRate: true,
        aspectRatio: true,
        fullscreen: true,
        fullscreenWeb: true,
        subtitleOffset: true,
        miniProgressBar: true,
        playsInline: true,
        airplay: true,
        lock: true,
        fastForward: true,
        gesture: true,
        moreVideoAttr: {
          playsInline: true,
          disablePictureInPicture: false,
        },
        plugins: [
          artplayerPluginDanmuku({
            danmuku: danmakuLoader,
            speed: danmakuInitial.speed,
            opacity: danmakuInitial.opacity,
            fontSize: danmakuInitial.fontSize,
            margin: [10, 100],
            antiOverlap: true,
            synchronousPlayback: true,
            mode: 0,
            modes: [0],
            visible: danmakuInitial.visible,
            emitter: false,
            filter: (danmu: Danmu) => {
              const blocklist = danmakuSettingsRef.current.blocklist;
              if (!blocklist.length) return true;
              const text = String((danmu as { text?: string }).text ?? "");
              return !blocklist.some((word) => text.includes(word));
            },
          }),
        ],
      };

      if (isHls) {
        option.customType = {
          m3u8: (video: HTMLVideoElement, m3u8Url: string, art: Artplayer) => {
            attachHls(video, m3u8Url, art, autoplay, resumeAt);
          },
        };
      }

      const art = new Artplayer(option);
      artRef.current = art;

      art.on("ready", () => {
        const plugin = (art as any).plugins?.artplayerPluginDanmuku;
        if (plugin) danmukuRef.current = plugin;
        // TV 模式：进入详情即由播放器接管遥控器，方向键直接快进快退
        if (isTvMode()) claimPlayerFocus();
        applyPresentationRef.current();
        setPlayerReady((n) => n + 1);
      });

      // 出画即认定本线路可用，撤销首帧看门狗
      const markAlive = () => {
        if (!firstFrameRef.current) {
          const video = art.video as HTMLVideoElement;
          const elapsed = switchStartedAtRef.current
            ? Math.round(performance.now() - switchStartedAtRef.current)
            : 0;
          diag(
            "player",
            `first frame rendered t=${video.currentTime.toFixed(1)} in ${elapsed}ms`,
          );
          switchStartedAtRef.current = 0;
        }
        firstFrameRef.current = true;
        window.clearTimeout(stallTimerRef.current);
      };

      // 起播后 2.6s 检查是否「有声黑屏」或始终没有渲染帧
      const scheduleDecodeCheck = () => {
        window.clearTimeout(decodeCheckTimerRef.current);
        if (decodeCheckFiredRef.current) return;
        decodeCheckTimerRef.current = window.setTimeout(() => {
          const currentArt = artRef.current;
          const video = currentArt?.video as HTMLVideoElement | undefined;
          if (
            disposedRef.current ||
            !currentArt ||
            !video ||
            decodeCheckFiredRef.current ||
            video.paused ||
            video.seeking ||
            video.ended
          ) {
            return;
          }
          const noDims = video.videoWidth === 0 && video.currentTime > 0.3;
          let frames: number | null = null;
          let noFrames = false;
          try {
            const quality = video.getVideoPlaybackQuality?.();
            if (quality && typeof quality.totalVideoFrames === "number") {
              frames = quality.totalVideoFrames;
              noFrames =
                video.currentTime > 1.5 &&
                video.readyState >= 2 &&
                frames === 0;
            }
          } catch {
            /* 部分 WebView 无该 API */
          }
          if (!noDims && !noFrames) return;
          decodeCheckFiredRef.current = true;
          diag(
            "watchdog",
            `decode check failed dims=${video.videoWidth}x${video.videoHeight} frames=${
              frames === null ? "n/a" : frames
            } t=${video.currentTime.toFixed(1)}`,
          );
          if (
            !usingHlsRef.current &&
            !hlsFallbackRef.current &&
            Hls.isSupported() &&
            isM3u8(currentSrcRef.current)
          ) {
            hlsFallbackRef.current = true;
            diag("player", "ladder: native HLS -> hls.js (decode check)");
            const target = activeProgressTargetRef.current;
            attachHls(
              video,
              currentSrcRef.current,
              currentArt,
              true,
              getProgress(target.title, target.episode),
            );
            return;
          }
          reportError("decode");
        }, 2600);
      };
      decodeCheckRef.current = scheduleDecodeCheck;

      art.on("video:playing", () => {
        markAlive();
        isPlayingRef.current = true;
        setGestureMode((mode) => (mode === "unmute" ? "unmute" : null));
        engageKeepAwake(true);
        scheduleDecodeCheck();
      });
      art.on("video:canplay", markAlive);
      art.on("video:waiting", () => diag("player", "video waiting (buffering)"));
      art.on("video:stalled", () => diag("player", "video stalled event"));

      // ── 全屏：去掉依赖浏览器 Fullscreen API 的内置按钮，改用 Tauri 窗口全屏 ──
      const syncIcon = (fullscreen: boolean) => {
        const btn = (art.controls as Record<string, HTMLElement | undefined>)
          .windowFullscreen;
        if (!btn) return;
        btn.innerHTML = fullscreen
          ? art.icons.fullscreenOff.outerHTML
          : art.icons.fullscreenOn.outerHTML;
        btn.setAttribute("aria-label", fullscreen ? "退出全屏" : "全屏");
      };
      syncFullscreenIconRef.current = syncIcon;

      if (art.controls.fullscreen) art.controls.remove("fullscreen");
      if (art.controls.fullscreenWeb) art.controls.remove("fullscreenWeb");
      art.controls.add({
        name: "windowFullscreen",
        position: "right",
        index: 70,
        html: art.icons.fullscreenOn.outerHTML,
        tooltip: "全屏",
        click: () => void toggleWindowFullscreen(),
      });
      art.on("dblclick", () => void toggleWindowFullscreen());

      // 同步系统侧触发的全屏变化（绿色按钮、Esc、系统手势）
      import("@tauri-apps/api/window")
        .then(({ getCurrentWindow }) => {
          const win = getCurrentWindow();
          const sync = () =>
            win
              .isFullscreen()
              .then((value) => {
                isFullscreenRef.current = value;
                syncIcon(value);
              })
              .catch(() => undefined);
          void sync();
          win
            .onResized(() => void sync())
            .then((unlisten) => {
              unlistenResizeRef.current?.();
              unlistenResizeRef.current = unlisten;
            })
            .catch(() => undefined);
        })
        .catch(() => undefined);

      // ── 播放/暂停只保存进度，不再清空缓冲、不再 mute 音频 ──
      art.on("pause", () => {
        saveProgress(true);
        isPlayingRef.current = false;
        if (!switchingRef.current) engageKeepAwake(false);
      });
      art.on("video:timeupdate", () => {
        saveProgress();
        const outroAt = outroAtRef.current;
        const video = art.video as HTMLVideoElement;
        if (
          !outroAt ||
          outroTriggeredRef.current ||
          switchingRef.current ||
          video.paused ||
          video.ended ||
          video.currentTime < outroAt
        ) {
          return;
        }
        // 到达片尾判定点：视为播完，交给上层连播下一集
        outroTriggeredRef.current = true;
        isPlayingRef.current = false;
        engageKeepAwake(false);
        const target = activeProgressTargetRef.current;
        clearProgress(target.title, target.episode);
        diag("player", `outro reached ep="${target.episode}" at ${video.currentTime.toFixed(1)}s`);
        try {
          video.pause();
        } catch {
          /* ignore */
        }
        onEndedRef.current?.();
      });
      art.on("video:ended", () => {
        if (switchingRef.current) return;
        isPlayingRef.current = false;
        engageKeepAwake(false);
        const target = activeProgressTargetRef.current;
        clearProgress(target.title, target.episode);
        diag("player", `ended ep="${target.episode}"`);
        // 交给上层决定是否连播下一集
        onEndedRef.current?.();
      });

      // ── 错误回退：原生 → hls.js；hls.js 已在 attachHls 内回退原生 ──
      art.on("video:error", () => {
        if (disposedRef.current) return;
        const video = art.video as HTMLVideoElement;
        const errorCode = video.error?.code ?? 0;
        diag(
          "player",
          `video error code=${errorCode} message="${
            video.error?.message ?? ""
          }"`,
        );
        if (
          !usingHlsRef.current &&
          !hlsFallbackRef.current &&
          Hls.isSupported() &&
          isM3u8(currentSrcRef.current)
        ) {
          hlsFallbackRef.current = true;
          diag("player", "ladder: native HLS -> hls.js");
          const target = activeProgressTargetRef.current;
          attachHls(
            video,
            currentSrcRef.current,
            art,
            true,
            getProgress(target.title, target.episode),
          );
          return;
        }
        const failure: PlayerFailureKind =
          errorCode === 2 ? "network" : errorCode === 3 || errorCode === 4 ? "decode" : "media";
        reportError(failure);
      });
    },
    [attachHls, engageKeepAwake, reportError, saveProgress, toggleWindowFullscreen],
  );

  // ── 交给悬浮小窗：先落一次进度，再暂停画面并停掉看门狗 ──
  useEffect(() => {
    const art = artRef.current;
    const video = art?.video as HTMLVideoElement | undefined;
    if (!detached) return;
    window.clearTimeout(stallTimerRef.current);
    window.clearTimeout(decodeCheckTimerRef.current);
    isPlayingRef.current = false;
    saveProgress(true);
    try {
      hlsRef.current?.stopLoad();
    } catch {
      /* ignore */
    }
    try {
      video?.pause();
    } catch {
      /* ignore */
    }
    engageKeepAwake(false);
  }, [detached, engageKeepAwake, saveProgress]);

  // ── 小窗收回主窗口：换过集就重新挂源，没换过就按库里的进度接着播 ──
  useEffect(() => {
    if (resumeSignal === 0 || detached) return;
    if (pendingSwitchRef.current) {
      // 小窗期间用户选过集：这里补一次真正的换源（进度按库里的走）
      pendingSwitchRef.current = false;
      appliedRef.current = { ...appliedRef.current, url: "" };
      setRetryCount((count) => count + 1);
      return;
    }
    const art = artRef.current;
    const video = art?.video as HTMLVideoElement | undefined;
    if (!video) return;
    const target = activeProgressTargetRef.current;
    const seconds = getProgress(target.title, target.episode);
    diag("player", `resume from float signal at ${seconds.toFixed(1)}s`);
    try {
      hlsRef.current?.startLoad(seconds > 1 ? seconds : undefined);
    } catch {
      /* ignore */
    }
    if (seconds > 1) {
      try {
        video.currentTime = seconds;
      } catch {
        /* ignore */
      }
    }
    tryPlay(video);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [resumeSignal, detached]);

  // ── 窗口关闭 / 刷新前把进度落库（小窗与主窗口互相接管都依赖它）──
  useEffect(() => {
    const flush = () => saveProgress(true);
    window.addEventListener("pagehide", flush);
    return () => window.removeEventListener("pagehide", flush);
  }, [saveProgress]);

  // ── 弹幕设置：样式即时生效；屏蔽词变化时重载弹幕列表以重新过滤 ──
  useEffect(() => {
    const plugin = danmukuRef.current;
    if (!plugin) return;
    const blockKey = danmaku.blocklist.join("|");
    const blocklistChanged = danmakuBlockKeyRef.current !== blockKey;
    danmakuBlockKeyRef.current = blockKey;
    try {
      plugin.config?.({
        visible: danmaku.visible,
        opacity: danmaku.opacity,
        fontSize: danmaku.fontSize,
        speed: danmaku.speed,
      });
      if (blocklistChanged) {
        plugin.reset?.();
        plugin.load?.();
      }
    } catch {
      /* ignore */
    }
  }, [danmaku, playerReady]);

  // ── 换源：只更新同一个播放器 ──
  useEffect(() => {
    if (!url || proxyInfo === null) return;
    // 小窗接管中不拉流；记一笔欠着的切换，收回主窗口时再补
    if (detachedRef.current) {
      pendingSwitchRef.current = true;
      return;
    }
    const ref = referer || domain(url);
    const isHls = isM3u8(url);
    const src = buildProxyUrl(proxyInfo, url, ref, extraHeaders);
    const target = { title: titleRef.current || "", episode: epRef.current || "" };
    const sameSource = appliedRef.current.url === url;
    const isRetry = appliedRef.current.retry !== retryCount;
    const resumeAt =
      sameSource && !isRetry ? 0 : getProgress(target.title, target.episode);

    diag(
      "player",
      `switch title="${target.title}" ep="${target.episode}" hls=${isHls} proxy=${proxyInfo.port} url=${safeUrl(url)}`,
    );

    // 先把旧剧集进度写到旧 key，再切换 active key，避免串集
    saveProgress(true);
    switchingRef.current = true;
    setHasError(false);
    setFailNote("");
    setGestureMode(null);
    nativeFallbackRef.current = false;
    hlsFallbackRef.current = false;
    currentSrcRef.current = src;
    activeProgressTargetRef.current = target;
    lastSaveRef.current = 0;

    // 新地址重新计时，并重新允许一次失败上报
    firstFrameRef.current = false;
    errorFiredRef.current = false;
    stallTicksRef.current = 0;
    recoverTriedRef.current = false;
    decodeCheckFiredRef.current = false;
    isPlayingRef.current = false;
    switchStartedAtRef.current = performance.now();
    lastObservedRef.current = { time: 0, readyState: 0 };
    window.clearTimeout(stallTimerRef.current);
    window.clearTimeout(decodeCheckTimerRef.current);
    stallTimerRef.current = window.setTimeout(() => {
      if (
        disposedRef.current ||
        firstFrameRef.current ||
        gestureModeRef.current !== null
      ) {
        return;
      }
      console.warn("[player] 首帧超时，交给上层自动换线路/换源");
      diag("watchdog", `first-frame timeout (${STALL_TIMEOUT_MS}ms)`);
      reportError("timeout");
    }, STALL_TIMEOUT_MS);

    const art = artRef.current;
    if (art && (!sameSource || resumeAt === 0)) {
      // 换集/重播时立即清掉旧位置，避免切换瞬间把上一集进度写进新 key
      try {
        (art.video as HTMLVideoElement).currentTime = 0;
      } catch {
        /* ignore */
      }
    }
    if (!art) {
      createPlayer(src, isHls, true, resumeAt);
    } else if (isHls && hlsRef.current) {
      resumeAtRef.current = resumeAt;
      autoplayRef.current = true;
      hlsRef.current.loadSource(src);
    } else if (isHls) {
      attachHls(
        art.video as HTMLVideoElement,
        src,
        art,
        true,
        resumeAt,
      );
    } else {
      playDirect(art.video as HTMLVideoElement, src, true, resumeAt);
    }

    // 切集后重新加载弹幕
    try {
      danmukuRef.current?.reset?.();
    } catch {
      /* ignore */
    }
    // 同一播放器复用（hls.js 换清单）时 playing 事件不会再次触发，这里补一次解码检查
    decodeCheckRef.current?.();
    window.setTimeout(() => {
      try {
        danmukuRef.current?.load?.();
      } catch {
        /* ignore */
      }
    }, 80);

    appliedRef.current = {
      url,
      key: playKey ?? 0,
      retry: retryCount,
    };
    window.setTimeout(() => {
      switchingRef.current = false;
    }, 1200);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [url, referer, playKey, proxyInfo, retryCount, title, episodeLabel, extraHeaders]);

  // ── 窗口隐藏：停止拉流并暂停；恢复时续播 ──
  useEffect(() => {
    const onVisibility = () => {
      const art = artRef.current;
      if (!art) return;
      const video = art.video as HTMLVideoElement;
      if (document.hidden) {
        wasPlayingRef.current = !video.paused && !video.ended;
        hlsRef.current?.stopLoad();
        video.pause();
        saveProgress(true);
      } else if (wasPlayingRef.current) {
        hlsRef.current?.startLoad(video.currentTime);
        tryPlay(video);
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, [saveProgress, tryPlay]);

  // ── 播放中看门狗：连续约 15 秒无数据且进度不前进 → 先尝试恢复，仍失败则换线路/换源 ──
  useEffect(() => {
    const timer = window.setInterval(() => {
      const art = artRef.current;
      if (!art || disposedRef.current) return;
      const video = art.video as HTMLVideoElement;
      if (video.paused || video.ended || video.seeking) {
        stallTicksRef.current = 0;
        lastObservedRef.current = {
          time: video.currentTime,
          readyState: video.readyState,
        };
        return;
      }
      const last = lastObservedRef.current;
      const progressed = Math.abs(video.currentTime - last.time) > 0.05;
      const hasData = video.readyState >= 3;
      lastObservedRef.current = {
        time: video.currentTime,
        readyState: video.readyState,
      };
      if (progressed || hasData) {
        stallTicksRef.current = 0;
        recoverTriedRef.current = false;
        return;
      }
      stallTicksRef.current += 1;
      if (stallTicksRef.current < 5) return;
      stallTicksRef.current = 0;
      if (!recoverTriedRef.current) {
        recoverTriedRef.current = true;
        diag(
          "watchdog",
          `stall detected t=${video.currentTime.toFixed(1)} readyState=${
            video.readyState
          }, try recover`,
        );
        try {
          hlsRef.current?.startLoad();
        } catch {
          /* ignore */
        }
      } else {
        diag(
          "watchdog",
          `stall persists t=${video.currentTime.toFixed(1)}, fallback`,
        );
        reportError("timeout");
      }
    }, 3000);
    return () => window.clearInterval(timer);
  }, [reportError]);

  const handleExportDiagnostics = async () => {
    try {
      const path = await exportDiagnostics();
      setDiagPath(path);
      diag("diag", `exported to ${path}`);
    } catch (error) {
      setDiagPath(error instanceof Error ? error.message : String(error));
    }
  };

  // ── 卸载清理 ──
  useEffect(() => {
    return () => {
      disposedRef.current = true;
      window.clearTimeout(stallTimerRef.current);
      window.clearTimeout(decodeCheckTimerRef.current);
      isPlayingRef.current = false;
      decodeCheckRef.current = null;
      switchingRef.current = false;
      unlistenResizeRef.current?.();
      unlistenResizeRef.current = null;
      syncFullscreenIconRef.current = null;
      // 离开播放器时退出窗口全屏，避免把列表页留在全屏状态
      if (isFullscreenRef.current) {
        isFullscreenRef.current = false;
        import("@tauri-apps/api/window")
          .then(({ getCurrentWindow }) =>
            getCurrentWindow().setFullscreen(false),
          )
          .catch(() => undefined);
      }
      saveProgress(true);
      const video = artRef.current?.video as HTMLVideoElement | undefined;
      if (video) clearMetaHandler(video);
      hlsRef.current?.destroy();
      hlsRef.current = null;
      if (video) {
        try {
          video.pause();
          video.removeAttribute("src");
          video.load();
        } catch {
          /* ignore */
        }
      }
      artRef.current?.destroy(true);
      artRef.current = null;
    };
  }, [clearMetaHandler, saveProgress]);

  return (
    <div
      ref={rootRef}
      className="fm-player relative h-full w-full"
      data-tv-player="1"
      data-picture-mode={pictureMode}
      tabIndex={0}
      onMouseDown={(event) => event.currentTarget.focus()}
      onFocus={() => setArtFocus(true)}
      onBlur={() => setArtFocus(false)}
      onKeyDown={(event) => {
        // 遥控器 OK 键：Artplayer 只绑了 Space，这里补上 Enter 播放/暂停
        if (!isTvMode() || event.key !== "Enter") return;
        event.preventDefault();
        event.stopPropagation();
        artRef.current?.toggle();
      }}
    >
      <svg className="fm-sharpen-defs" aria-hidden="true" focusable="false">
        <defs>
          <filter
            id={sharpenFilterId}
            x="0"
            y="0"
            width="100%"
            height="100%"
            colorInterpolationFilters="sRGB"
          >
            <feConvolveMatrix
              order="3"
              kernelMatrix={sharpenKernel(sharpen).join(" ")}
              divisor="1"
              bias="0"
              edgeMode="duplicate"
              preserveAlpha="true"
            />
          </filter>
        </defs>
      </svg>
      {tunWarning && (
        <div
          className="absolute left-0 right-0 top-0 z-50 flex items-center gap-3 px-4 py-2 text-[12px]"
          style={{
            background: "rgba(255,149,0,0.92)",
            color: "white",
          }}
        >
          <svg
            className="h-4 w-4 shrink-0"
            fill="none"
            stroke="currentColor"
            viewBox="0 0 24 24"
          >
            <path
              strokeLinecap="round"
              strokeLinejoin="round"
              strokeWidth={2}
              d="M12 9v2m0 4h.01m-6.938 4h13.856c1.54 0 2.502-1.667 1.732-2.5L13.732 4c-.77-.833-1.964-.833-2.732 0L4.082 16.5c-.77.833.192 2.5 1.732 2.5z"
            />
          </svg>
          <span className="flex-1 leading-relaxed">
            检测到虚拟网卡模式代理（如 Clash TUN、Surge），可能影响视频加载。
            请尝试
            <span
              className="font-semibold underline cursor-pointer"
              onClick={() => setTunWarning(false)}
            >
              关闭代理
            </span>
            ， 或在代理客户端中将视频 CDN 域名加入「直连/绕过」规则。
          </span>
          <button
            onClick={() => setTunWarning(false)}
            className="shrink-0 rounded p-0.5 transition-colors hover:bg-white/20"
            aria-label="关闭提示"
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
                strokeWidth={2}
                d="M6 18L18 6M6 6l12 12"
              />
            </svg>
          </button>
        </div>
      )}
      {hasError && (
        <div
          className="absolute inset-0 z-50 flex flex-col items-center justify-center gap-4"
          style={{
            background: "rgba(0,0,0,0.85)",
            backdropFilter: "blur(8px)",
          }}
        >
          <svg
            className="h-10 w-10"
            style={{ color: "rgba(255,255,255,0.4)" }}
            fill="none"
            stroke="currentColor"
            viewBox="0 0 24 24"
          >
            <path
              strokeLinecap="round"
              strokeLinejoin="round"
              strokeWidth={1.5}
              d="M12 9v2m0 4h.01M5.07 19H19a2 2 0 001.75-2.75L13.75 4a2 2 0 00-3.5 0L3.25 16.25A2 2 0 005.07 19z"
            />
          </svg>
          <p
            className="text-[15px] font-medium"
            style={{ color: "rgba(255,255,255,0.6)" }}
          >
            已自动尝试过其他线路，仍未播放成功
          </p>
          {failNote && (
            <p
              className="max-w-[86%] break-all text-center text-[11px]"
              style={{ color: "rgba(255,255,255,0.38)" }}
              title="失败类型 · 距起播耗时 · 画面尺寸 · 播放地址"
            >
              {failNote}
            </p>
          )}
          <button
            onClick={() => {
              setHasError(false);
              onRetryRef.current?.();
              setRetryCount((count) => count + 1);
            }}
            className="flex items-center gap-2 rounded-xl px-5 py-2.5 text-[14px] font-semibold transition-all duration-200 active:scale-[0.95]"
            style={{
              background: "var(--gradient-hero)",
              color: "#fff",
              boxShadow: "0 12px 30px rgba(99,102,241,0.34)",
            }}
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
                strokeWidth={2}
                d="M4 4v5h.582m15.356 2A8.001 8.001 0 004.582 9m0 0H9m11 11v-5h-.581m0 0a8.003 8.003 0 01-15.357-2m15.357 2H15"
              />
            </svg>
            重新播放
          </button>
          <button
            onClick={() => void handleExportDiagnostics()}
            className="rounded-xl px-4 py-1.5 text-[12px] font-medium transition-all duration-200 active:scale-[0.96]"
            style={{
              border: "1px solid rgba(255,255,255,0.2)",
              color: "rgba(255,255,255,0.7)",
            }}
            title="把播放器的降级/超时/错误记录导出成文件，方便排查"
          >
            导出诊断日志
          </button>
          {diagPath && (
            <p
              className="max-w-[80%] break-all text-center text-[11px]"
              style={{ color: "rgba(255,255,255,0.45)" }}
            >
              {diagPath}
            </p>
          )}
        </div>
      )}
      {gestureMode && !hasError && (
        <button
          type="button"
          className="absolute left-1/2 top-1/2 z-50 -translate-x-1/2 -translate-y-1/2 rounded-full px-4 py-2 text-[12.5px] font-medium"
          style={{
            background: "rgba(18,18,26,0.9)",
            border: "1px solid rgba(255,255,255,0.18)",
            color: "#e5e7eb",
            boxShadow: "0 12px 30px rgba(0,0,0,0.45)",
          }}
          onClick={() => {
            const video = artRef.current?.video as HTMLVideoElement | undefined;
            setGestureMode(null);
            if (!video) return;
            video.muted = false;
            video.play().catch(() => undefined);
          }}
        >
          {gestureMode === "unmute" ? "点这里开声" : "点这里继续播放"}
        </button>
      )}
      <div ref={containerRef} className="relative h-full w-full bg-black" />
    </div>
  );
}
