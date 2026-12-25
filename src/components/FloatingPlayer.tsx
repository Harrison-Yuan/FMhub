import { useCallback, useEffect, useRef, useState } from "react";
import {
  decodeExtraHeaders,
  type FloatEpisode,
  type FloatRequest,
} from "../lib/api";
import {
  closeFloatingPlayer,
  onFloatingPlayerLoad,
  readFloatPinned,
  takeFloatingRequest,
  toggleFloatingOntop,
} from "../lib/floating";
import {
  DANMAKU_DEFAULTS,
  normalizeDanmakuSettings,
  normalizePictureMode,
  normalizeQuality,
  pictureModeSettingKey,
  type DanmakuSettings,
  type PictureMode,
  type QualityPref,
} from "../lib/playerDisplay";
import { getSetting } from "../lib/store";
import { diag } from "../lib/diag";
import { cleanEpisodeLabel } from "../lib/utils";
import { VideoPlayer } from "./VideoPlayer";

/** 小窗里的呈现设置全部沿用主窗口的本地偏好，两边观感一致 */
function readPreferences(title: string) {
  const pictureMode = normalizePictureMode(
    getSetting(pictureModeSettingKey(title), "fit"),
  ) as PictureMode;
  const quality = normalizeQuality(getSetting("video_quality", "auto")) as QualityPref;
  const sharpen = Number(getSetting("video_sharpen", "0"));
  let skip: { intro?: number; outro?: number } = {};
  try {
    skip = JSON.parse(getSetting(`series_skip::${title}`, "{}"));
  } catch {
    skip = {};
  }
  let danmaku: DanmakuSettings = DANMAKU_DEFAULTS;
  try {
    danmaku = normalizeDanmakuSettings(JSON.parse(getSetting("danmaku_settings", "{}")));
  } catch {
    danmaku = DANMAKU_DEFAULTS;
  }
  return {
    pictureMode,
    quality,
    sharpen: Number.isFinite(sharpen) ? Math.max(0, Math.min(100, sharpen)) : 0,
    keepAwake: getSetting("keep_awake", "1") !== "0",
    introSkip: Math.max(0, Math.round(Number(skip.intro) || 0)),
    outroSkip: Math.max(0, Math.round(Number(skip.outro) || 0)),
    danmaku,
  };
}

/**
 * 悬浮小窗页面：只放一个播放器 + 一条极薄的控制条。
 * 播放内容通过后端命令取回（地址与鉴权头不进 URL），之后由主窗口推送更新。
 */
export function FloatingPlayer() {
  const [request, setRequest] = useState<FloatRequest | null>(null);
  const [playKey, setPlayKey] = useState(0);
  const [pinned, setPinned] = useState(() => readFloatPinned());
  const requestRef = useRef<FloatRequest | null>(null);
  requestRef.current = request;
  // 本集已经试过的备选线路
  const usedAltsRef = useRef<string[]>([]);

  useEffect(() => {
    let alive = true;
    void takeFloatingRequest().then((payload) => {
      if (!alive || !payload?.src) return;
      usedAltsRef.current = [];
      setRequest(payload);
      setPlayKey((key) => key + 1);
      diag("float", `小窗起播 ep="${payload.episode}" alts=${payload.alts?.length ?? 0}`);
    });
    const unlisten = onFloatingPlayerLoad((payload) => {
      usedAltsRef.current = [];
      setRequest(payload);
      setPlayKey((key) => key + 1);
      diag("float", `小窗换内容 ep="${payload.episode}"`);
    });
    return () => {
      alive = false;
      unlisten();
    };
  }, []);

  /** 连播：小窗没有选集列表，靠主窗口带进来的队列往后走 */
  const handleEnded = useCallback(() => {
    const current = requestRef.current;
    const queue = current?.queue ?? [];
    if (!current?.autoNext || queue.length === 0) return;
    const index = queue.findIndex((item) => item.label === current.episode);
    const next: FloatEpisode | undefined =
      index >= 0 ? queue[index + 1] : queue[0];
    if (!next?.url) return;
    usedAltsRef.current = [];
    setRequest({ ...current, src: next.url, episode: next.label });
    setPlayKey((key) => key + 1);
  }, []);

  /** 换线：这条线路放不出来，按主窗口带过来的同集其他线路依次重试 */
  const handleError = useCallback(() => {
    const current = requestRef.current;
    const alts = current?.alts ?? [];
    if (!current) return;
    const used = usedAltsRef.current;
    const next = alts.find((item) => !used.includes(item.url));
    if (!next?.url) return;
    usedAltsRef.current = [...used, next.url];
    diag("float", `本条线路失败，换备选线路起播`);
    setRequest({
      ...current,
      src: next.url,
      referer: next.referer || current.referer,
    });
    setPlayKey((key) => key + 1);
  }, []);

  const returnToMain = useCallback(() => {
    void closeFloatingPlayer();
  }, []);

  const togglePin = useCallback(() => {
    const next = !pinned;
    setPinned(next);
    void toggleFloatingOntop(next);
  }, [pinned]);

  // 空格 / K 播放暂停，←/→ 快退快进：小窗里没有 Artplayer 的工具条焦点
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") returnToMain();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [returnToMain]);

  const preferences = request ? readPreferences(request.title) : null;

  return (
    <div className="fm-float-root">
      <div className="fm-float-bar">
        <span className="fm-float-title" title={request?.title ?? ""}>
          {request
            ? `${request.title} · ${cleanEpisodeLabel(request.episode)}`
            : "小窗播放"}
        </span>
        <button
          type="button"
          className="fm-float-btn"
          aria-pressed={pinned}
          onClick={togglePin}
          title={pinned ? "取消置顶" : "保持置顶"}
        >
          {pinned ? "置顶" : "悬浮"}
        </button>
        <button
          type="button"
          className="fm-float-btn"
          onClick={returnToMain}
          title="把播放收回主窗口（Esc）"
        >
          收回
        </button>
      </div>
      <div className="fm-float-stage">
        {request?.src && preferences ? (
          <VideoPlayer
            url={request.src}
            referer={request.referer || undefined}
            extraHeaders={decodeExtraHeaders(request.hdr)}
            title={request.title}
            episodeLabel={request.episode}
            playKey={playKey}
            pictureMode={preferences.pictureMode}
            quality={preferences.quality}
            sharpen={preferences.sharpen}
            keepAwake={preferences.keepAwake}
            introSkip={preferences.introSkip}
            outroSkip={preferences.outroSkip}
            danmaku={preferences.danmaku}
            onEnded={handleEnded}
            onError={handleError}
          />
        ) : (
          <p className="fm-float-empty">正在准备小窗播放…</p>
        )}
      </div>
    </div>
  );
}
