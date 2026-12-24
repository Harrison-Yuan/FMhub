import { useCallback, useEffect, useRef, useState } from "react";
import Artplayer from "artplayer";
import type { Option } from "artplayer";
import artplayerPluginDanmuku, { type Danmu } from "artplayer-plugin-danmuku";
import Hls from "hls.js";
import hlsWorkerPath from "hls.js/dist/hls.worker.js?url";
import {
  buildProxyUrl,
  checkProxyMode,
  getProxyInfo,
  type ProxyInfo,
} from "../lib/api";
import { claimTvFocus, isTvMode } from "../lib/tv";
import { clearProgress, getProgress, setProgress } from "../lib/store";
import { diag, exportDiagnostics, safeUrl } from "../lib/diag";

interface Props {
  url: string;
  referer?: string;
  title?: string;
  episodeLabel?: string;
  playKey?: number;
  /** 需要注入到代理请求的额外头（如 CDN 鉴权） */
  extraHeaders?: Record<string, string>;
  /** 播完回调：用于自动连播下一集 */
  onEnded?: () => void;
  /** 播放失败（含首帧超时）：上层据此自动换线路 / 换源 */
  onError?: () => void;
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
  onEnded,
  onError,
  onRetry,
}: Props) {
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
  const [retryCount, setRetryCount] = useState(0);
  const [diagPath, setDiagPath] = useState("");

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
  }, []);

  const clearMetaHandler = useCallback((video: HTMLVideoElement) => {
    if (metaHandlerRef.current) {
      video.removeEventListener("loadedmetadata", metaHandlerRef.current);
      metaHandlerRef.current = null;
    }
  }, []);

  /**
   * 上报不可恢复的播放失败：同一地址只报一次，
   * 由上层决定「换线路 → 换源」，全部失败时保留错误遮罩供手动重试。
   */
  const reportError = useCallback(() => {
    if (disposedRef.current || errorFiredRef.current) return;
    errorFiredRef.current = true;
    window.clearTimeout(stallTimerRef.current);
    diag("player", `reportError: line/source fallback (url=${safeUrl(currentSrcRef.current)})`);
    setHasError(true);
    onErrorRef.current?.();
  }, []);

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
        if (
          resumeAt > 5 &&
          Number.isFinite(video.duration) &&
          resumeAt < video.duration - 5
        ) {
          video.currentTime = resumeAt;
        }
        if (autoplay) void video.play().catch(() => undefined);
      };
      metaHandlerRef.current = onMeta;
      video.addEventListener("loadedmetadata", onMeta);
      video.src = src;
      video.load();
    },
    [clearMetaHandler],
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
          setHasError(true);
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
        const target = resumeAtRef.current;
        resumeAtRef.current = 0;
        if (
          target > 5 &&
          Number.isFinite(video.duration) &&
          target < video.duration - 5
        ) {
          video.currentTime = target;
        }
        if (autoplayRef.current) void video.play().catch(() => undefined);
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
          reportError();
        }
      });

      hls.attachMedia(video);
      hls.loadSource(src);
    },
    [applyQuality, clearMetaHandler, playDirect, reportError],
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
        if (danmu.length > 0) {
          console.log(`[danmaku] loaded ${danmu.length} items for "${currentTitle}"`);
        }
        return danmu as Danmu[];
      };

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
            speed: 3,
            opacity: 0.8,
            fontSize: 20,
            margin: [10, 100],
            antiOverlap: true,
            synchronousPlayback: true,
            mode: 0,
            modes: [0],
            visible: true,
            emitter: false,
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
      });

      // 出画即认定本线路可用，撤销首帧看门狗
      const markAlive = () => {
        if (!firstFrameRef.current) {
          const video = art.video as HTMLVideoElement;
          diag("player", `first frame rendered t=${video.currentTime.toFixed(1)}`);
        }
        firstFrameRef.current = true;
        window.clearTimeout(stallTimerRef.current);
      };
      art.on("video:playing", markAlive);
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
      art.on("pause", () => saveProgress(true));
      art.on("video:timeupdate", () => saveProgress());
      art.on("video:ended", () => {
        if (switchingRef.current) return;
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
        diag(
          "player",
          `video error code=${video.error?.code ?? 0} message="${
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
        reportError();
      });
    },
    [attachHls, reportError, saveProgress, toggleWindowFullscreen],
  );

  // ── 换源：只更新同一个播放器 ──
  useEffect(() => {
    if (!url || proxyInfo === null) return;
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
    lastObservedRef.current = { time: 0, readyState: 0 };
    window.clearTimeout(stallTimerRef.current);
    stallTimerRef.current = window.setTimeout(() => {
      if (disposedRef.current || firstFrameRef.current) return;
      console.warn("[player] 首帧超时，交给上层自动换线路/换源");
      diag("watchdog", `first-frame timeout (${STALL_TIMEOUT_MS}ms)`);
      reportError();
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
        void video.play().catch(() => undefined);
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, [saveProgress]);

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
        reportError();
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
      className="relative h-full w-full"
      data-tv-player="1"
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
      <div ref={containerRef} className="relative h-full w-full bg-black" />
    </div>
  );
}
