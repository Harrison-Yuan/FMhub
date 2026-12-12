import { useCallback, useEffect, useRef, useState } from "react";
import Artplayer from "artplayer";
import type { Option } from "artplayer";
import artplayerPluginDanmuku, { type Danmu } from "artplayer-plugin-danmuku";
import Hls from "hls.js";
import hlsWorkerPath from "hls.js/dist/hls.worker.js?url";
import { getProxyPort } from "../lib/api";

interface Props {
  url: string;
  referer?: string;
  title?: string;
  episodeLabel?: string;
  playKey?: number;
}

interface DanmuItem {
  text: string;
  mode: number;
  color: string;
  time: number;
}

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

function toProxyUrl(port: number, url: string, referer: string) {
  if (!port) return url;
  return `http://127.0.0.1:${port}/proxy?url=${encodeURIComponent(
    url,
  )}&ref=${encodeURIComponent(referer)}`;
}

function progressKey(title?: string, episode?: string) {
  if (!title) return "";
  return `mediafree:progress:${title}::${episode || ""}`;
}

function readProgress(key: string): number {
  if (!key) return 0;
  try {
    const value = Number(localStorage.getItem(key));
    return Number.isFinite(value) && value > 0 ? value : 0;
  } catch {
    return 0;
  }
}

function writeProgress(key: string, seconds: number) {
  if (!key) return;
  try {
    localStorage.setItem(key, String(Math.floor(seconds)));
  } catch {
    /* ignore */
  }
}

function clearProgress(key: string) {
  if (!key) return;
  try {
    localStorage.removeItem(key);
  } catch {
    /* ignore */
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
}: Props) {
  const containerRef = useRef<HTMLDivElement>(null);
  const artRef = useRef<Artplayer | null>(null);
  const hlsRef = useRef<Hls | null>(null);
  const danmukuRef = useRef<any>(null);
  const titleRef = useRef(title);
  titleRef.current = title;
  const epRef = useRef(episodeLabel);
  epRef.current = episodeLabel;

  const [proxyPort, setProxyPort] = useState<number | null>(null);
  const [tunWarning, setTunWarning] = useState(false);
  const [hasError, setHasError] = useState(false);
  const [retryCount, setRetryCount] = useState(0);

  const usingHlsRef = useRef(false);
  const nativeFallbackRef = useRef(false);
  const hlsFallbackRef = useRef(false);
  const currentSrcRef = useRef("");
  const activeProgressKeyRef = useRef("");
  const resumeAtRef = useRef(0);
  const autoplayRef = useRef(true);
  const lastSaveRef = useRef(0);
  const wasPlayingRef = useRef(false);
  const switchingRef = useRef(false);
  const disposedRef = useRef(false);
  const metaHandlerRef = useRef<(() => void) | null>(null);
  const appliedRef = useRef({ url: "", key: -1, retry: -1 });

  // ── 代理端口 & TUN 检测 ──
  useEffect(() => {
    disposedRef.current = false;
    let alive = true;
    getProxyPort()
      .then((port) => {
        if (alive) setProxyPort(port);
      })
      .catch(() => {
        if (alive) setProxyPort(0);
      });
    import("../lib/api").then(({ checkProxyMode }) =>
      checkProxyMode().then((info) => {
        if (alive && info.has_tun) setTunWarning(true);
      }),
    );
    return () => {
      alive = false;
    };
  }, []);

  const saveProgress = useCallback((force = false) => {
    if (switchingRef.current) return;
    const art = artRef.current;
    if (!art) return;
    const video = art.video as HTMLVideoElement;
    const key = activeProgressKeyRef.current;
    if (!key || !Number.isFinite(video.currentTime) || !Number.isFinite(video.duration)) {
      return;
    }
    const now = Date.now();
    if (!force && now - lastSaveRef.current < 5000) return;
    lastSaveRef.current = now;
    if (video.currentTime > 5 && video.duration - video.currentTime > 10) {
      writeProgress(key, video.currentTime);
    }
  }, []);

  const clearMetaHandler = useCallback((video: HTMLVideoElement) => {
    if (metaHandlerRef.current) {
      video.removeEventListener("loadedmetadata", metaHandlerRef.current);
      metaHandlerRef.current = null;
    }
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

      if (!Hls.isSupported()) {
        usingHlsRef.current = false;
        if (video.canPlayType("application/vnd.apple.mpegurl")) {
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
        hls.destroy();
        if (hlsRef.current === hls) hlsRef.current = null;
        usingHlsRef.current = false;

        const nativeOk =
          video.canPlayType("application/vnd.apple.mpegurl") !== "" &&
          !nativeFallbackRef.current;
        if (nativeOk) {
          nativeFallbackRef.current = true;
          hlsFallbackRef.current = true;
          playDirect(
            video,
            currentSrcRef.current,
            true,
            readProgress(activeProgressKeyRef.current),
          );
        } else {
          setHasError(true);
        }
      });

      hls.attachMedia(video);
      hls.loadSource(src);
    },
    [applyQuality, clearMetaHandler, playDirect],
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
        theme: "#007aff",
        volume: 0.7,
        autoplay,
        autoSize: true,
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
      });

      // ── 全屏：拦截 Artplayer 内置全屏，改为 Tauri 桌面原生全屏 ──
      art.on("fullscreen", async (state) => {
        if (state) {
          art.fullscreen = false;
          try {
            const { getCurrentWindow } = await import("@tauri-apps/api/window");
            const win = getCurrentWindow();
            const isFullscreen = await win.isFullscreen();
            await win.setFullscreen(!isFullscreen);
          } catch {
            /* 非 Tauri 环境静默失败 */
          }
        }
      });

      // ── 播放/暂停只保存进度，不再清空缓冲、不再 mute 音频 ──
      art.on("pause", () => saveProgress(true));
      art.on("video:timeupdate", () => saveProgress());
      art.on("video:ended", () => {
        if (switchingRef.current) return;
        clearProgress(activeProgressKeyRef.current);
      });

      // ── 错误回退：原生 → hls.js；hls.js 已在 attachHls 内回退原生 ──
      art.on("video:error", () => {
        if (disposedRef.current) return;
        const video = art.video as HTMLVideoElement;
        if (
          !usingHlsRef.current &&
          !hlsFallbackRef.current &&
          Hls.isSupported() &&
          isM3u8(currentSrcRef.current)
        ) {
          hlsFallbackRef.current = true;
          attachHls(
            video,
            currentSrcRef.current,
            art,
            true,
            readProgress(activeProgressKeyRef.current),
          );
          return;
        }
        setHasError(true);
      });
    },
    [attachHls, saveProgress],
  );

  // ── 换源：只更新同一个播放器 ──
  useEffect(() => {
    if (!url || proxyPort === null) return;
    const ref = referer || domain(url);
    const isHls = isM3u8(url);
    const src = toProxyUrl(proxyPort, url, ref);
    const key = progressKey(titleRef.current, epRef.current);
    const sameSource = appliedRef.current.url === url;
    const isRetry = appliedRef.current.retry !== retryCount;
    const resumeAt = sameSource && !isRetry ? 0 : readProgress(key);

    // 先把旧剧集进度写到旧 key，再切换 active key，避免串集
    saveProgress(true);
    switchingRef.current = true;
    setHasError(false);
    nativeFallbackRef.current = false;
    hlsFallbackRef.current = false;
    currentSrcRef.current = src;
    activeProgressKeyRef.current = key;
    lastSaveRef.current = 0;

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
  }, [url, referer, playKey, proxyPort, retryCount, title, episodeLabel]);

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

  // ── 卸载清理 ──
  useEffect(() => {
    return () => {
      disposedRef.current = true;
      switchingRef.current = false;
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
    <div className="relative h-full w-full">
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
            播放失败，请重试或切换其他资源
          </p>
          <button
            onClick={() => {
              setHasError(false);
              setRetryCount((count) => count + 1);
            }}
            className="flex items-center gap-2 rounded-xl px-5 py-2.5 text-[14px] font-semibold transition-all duration-200 active:scale-[0.95]"
            style={{
              background: "var(--primary, #007aff)",
              color: "#fff",
              boxShadow: "0 4px 16px rgba(0,122,255,0.3)",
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
        </div>
      )}
      <div ref={containerRef} className="relative h-full w-full bg-black" />
    </div>
  );
}
