import { useState, useEffect, useRef } from "react";
import { VideoPlayer } from "./VideoPlayer";
import { EpisodeGrid } from "./EpisodeGrid";
import {
  downloadAdd,
  encodeExtraHeaders,
  fetchStoredProgress,
  persistProgress,
  playbackLinePlan,
  prefetchMedia,
  prefetchPlan,
  raceMediaLines,
} from "../lib/api";
import {
  closeFloatingPlayer,
  floatingPlays,
  onFloatingPlayerClosed,
  openFloatingPlayer,
  readFloatPinned,
  supportsFloatingPlayer,
} from "../lib/floating";
import type { VideoDetail, EpisodeItem, VideoItem } from "../types";
import { cleanEpisodeLabel, findEpisodeIndex, formatClock, getSourceDisplayName } from "../lib/utils";
import {
  DANMAKU_DEFAULTS,
  PICTURE_MODE_META,
  nextPictureMode,
  nextQuality,
  normalizeDanmakuSettings,
  normalizePictureMode,
  normalizeQuality,
  parseBlocklist,
  pictureModeSettingKey,
  qualityLabel,
  type DanmakuSettings,
  type PictureMode,
  type PlayerFailureKind,
  type QualityPref,
} from "../lib/playerDisplay";
import {
  addFavorite,
  getProgress,
  getSetting,
  isFavorite,
  removeFavorite,
  setProgress,
  setSetting,
} from "../lib/store";
import { ProxiedImg } from "./ProxiedImg";
import { isHandheldLandscape } from "../lib/tv";
import { toast } from "./Toast";
import { diag, isTauri, safeUrl } from "../lib/diag";

/** 片头/片尾跳过秒数上限（与 fm-core::playback::SERIES_SKIP_MAX_SECONDS 对齐） */
const SKIP_MAX_SECONDS = 600;

/** 起播前竞速的预算：宁可多等不到 1 秒，也不要对着坏线路等 12 秒首帧超时 */
const PRE_RACE_BUDGET_MS = 900;

function clampSkip(value: unknown): number {
  const num = Math.round(Number(value));
  return Number.isFinite(num) ? Math.min(SKIP_MAX_SECONDS, Math.max(0, num)) : 0;
}

interface Props {
  detail: VideoDetail;
  /** 当前选中的剧集标识地址（采集源即可播放地址；插件源为 park:// 标记） */
  playing: string | null;
  /** 实际播放地址；未提供时取 playing（采集源的常规路径） */
  videoUrl?: string | null;
  videoReferer?: string;
  videoHeaders?: Record<string, string>;
  /** 插件源正在解析真实播放地址 */
  videoResolving?: boolean;
  /** 同一部片在不同来源的候选，用于切换播放来源 */
  candidates: VideoItem[];
  activeItem: VideoItem;
  /** 从「继续观看」进入时指定的集数标签 */
  resumeEpisode?: string;
  /** 正在切换来源 */
  switching?: boolean;
  onPlay: (url: string, episodeLabel: string) => void;
  onSwitchSource: (item: VideoItem) => void;
  /** 本源所有线路都失败时，自动切到下一个候选源；返回是否已切换 */
  onFallbackSource?: (
    episodeLabel: string,
    failure?: PlayerFailureKind,
  ) => Promise<boolean>;
  onBack: () => void;
}

export function DetailView({
  detail,
  playing,
  videoUrl,
  videoReferer,
  videoHeaders,
  videoResolving,
  candidates,
  activeItem,
  resumeEpisode,
  switching,
  onPlay,
  onSwitchSource,
  onFallbackSource,
  onBack,
}: Props) {
  const groups = detail.source_groups;
  const defaultIdx = groups.findIndex(
    (g) => g.source_name === detail.source_name,
  );
  const [activeGroup, setActiveGroup] = useState(Math.max(0, defaultIdx));
  const currentGroup = groups[activeGroup];
  const episodes: EpisodeItem[] = currentGroup?.episodes ?? detail.episodes;
  const showAllEpisodes = episodes.length <= 30;

  const [showAll, setShowAll] = useState(showAllEpisodes);
  const [playingLabel, setPlayingLabel] = useState<string>("");
  const [playKey, setPlayKey] = useState(0);
  /**
   * 手机横屏时抽屉是盖在画面上的浮层，默认收起让视频先铺满；
   * 其余形态（桌面、电视、手机竖屏）保持展开，选集仍然是主操作区。
   */
  const [drawerOpen, setDrawerOpen] = useState(() => !isHandheldLandscape());
  /** 播放器顶部那排按钮：手机上默认收成一颗「⋯」，不然会把画面顶部压掉一条 */
  const [toolsOpen, setToolsOpen] = useState(false);
  /** 预取窗口复查间隔：水位与剩余集数都会随播放变化 */
  const PREFETCH_TICK_MS = 15_000;
  // 竞速得到的线路顺序（下标即分组序号），失败换线时优先按它选
  const lineOrderRef = useRef<number[]>([]);
  const raceKeyRef = useRef("");
  // 自动换线路：记录本集已经失败过的分组，避免来回兜圈子
  const triedGroupsRef = useRef<Set<number>>(new Set());
  const fallingBackRef = useRef(false);
  // 起播只引导一次；竞速结果不得覆盖用户已经手动选好的集
  const bootedRef = useRef(false);
  const userPickedRef = useRef(false);

  // ── 续播提示 & 下一集倒计时（借鉴红果的「播完自动接下一集」体验）──
  const [resumeSeconds, setResumeSeconds] = useState(0);
  const [upNext, setUpNext] = useState<{
    label: string;
    url: string;
    remaining: number;
  } | null>(null);
  const upNextTimerRef = useRef(0);
  const handlePlayRef = useRef<(url: string, label: string) => void>(() => {});

  const clearUpNext = () => {
    window.clearInterval(upNextTimerRef.current);
    upNextTimerRef.current = 0;
    setUpNext(null);
  };

  useEffect(() => {
    return () => window.clearInterval(upNextTimerRef.current);
  }, []);

  // ── 播放器呈现：画面铺放（按剧记忆）、锐化、防休眠、关灯 ──
  const [pictureMode, setPictureMode] = useState<PictureMode>("fit");
  const [sharpen, setSharpen] = useState(0);
  const [keepAwake, setKeepAwake] = useState(true);
  const [lightsOff, setLightsOff] = useState(false);
  const [enhanceOpen, setEnhanceOpen] = useState(false);
  const [raceLines, setRaceLines] = useState(
    () => getSetting("race_lines", "1") !== "0",
  );

  // ── 清晰度、按剧片头片尾跳过、弹幕设置 ──
  const [quality, setQuality] = useState<QualityPref>("auto");
  const [introSkip, setIntroSkip] = useState(0);
  const [outroSkip, setOutroSkip] = useState(0);
  const [danmaku, setDanmaku] = useState<DanmakuSettings>(DANMAKU_DEFAULTS);
  const [danmakuBlockText, setDanmakuBlockText] = useState("");
  const [skipOpen, setSkipOpen] = useState(false);
  const [danmakuOpen, setDanmakuOpen] = useState(false);

  useEffect(() => {
    setPictureMode(
      normalizePictureMode(getSetting(pictureModeSettingKey(detail.title), "fit")),
    );
    const strength = Number(getSetting("video_sharpen", "0"));
    setSharpen(
      Number.isFinite(strength) ? Math.max(0, Math.min(100, strength)) : 0,
    );
    setKeepAwake(getSetting("keep_awake", "1") !== "0");
    setRaceLines(getSetting("race_lines", "1") !== "0");
    setQuality(normalizeQuality(getSetting("video_quality", "auto")));
    // 片头片尾按剧记忆
    let intro = 0;
    let outro = 0;
    try {
      const parsed = JSON.parse(
        getSetting(`series_skip::${detail.title}`, "{}"),
      ) as { intro?: unknown; outro?: unknown };
      intro = clampSkip(parsed.intro);
      outro = clampSkip(parsed.outro);
    } catch {
      /* ignore */
    }
    setIntroSkip(intro);
    setOutroSkip(outro);
    // 弹幕设置
    let savedDanmaku = DANMAKU_DEFAULTS;
    try {
      savedDanmaku = normalizeDanmakuSettings(
        JSON.parse(getSetting("danmaku_settings", "{}")),
      );
    } catch {
      /* ignore */
    }
    setDanmaku(savedDanmaku);
    setDanmakuBlockText(savedDanmaku.blocklist.join("\n"));
  }, [detail.title]);

  const cyclePictureMode = () => {
    const next = nextPictureMode(pictureMode);
    setPictureMode(next);
    setSetting(pictureModeSettingKey(detail.title), next);
  };

  const changeSharpen = (value: number) => {
    const clamped = Math.max(0, Math.min(100, Math.round(value)));
    setSharpen(clamped);
    setSetting("video_sharpen", String(clamped));
  };

  const toggleKeepAwake = () => {
    const next = !keepAwake;
    setKeepAwake(next);
    setSetting("keep_awake", next ? "1" : "0");
  };

  const toggleRaceLines = () => {
    const next = !raceLines;
    setRaceLines(next);
    setSetting("race_lines", next ? "1" : "0");
    if (!next) lineOrderRef.current = [];
  };

  const cycleQuality = () => {
    const next = nextQuality(quality);
    setQuality(next);
    setSetting("video_quality", next);
  };

  const changeSkip = (which: "intro" | "outro", value: number) => {
    const clamped = clampSkip(value);
    const nextIntro = which === "intro" ? clamped : introSkip;
    const nextOutro = which === "outro" ? clamped : outroSkip;
    setIntroSkip(nextIntro);
    setOutroSkip(nextOutro);
    setSetting(
      `series_skip::${detail.title}`,
      JSON.stringify({ intro: nextIntro, outro: nextOutro }),
    );
  };

  const changeDanmaku = (patch: Partial<DanmakuSettings>) => {
    const next = normalizeDanmakuSettings({ ...danmaku, ...patch });
    setDanmaku(next);
    setSetting("danmaku_settings", JSON.stringify(next));
  };

  // ── 悬浮小窗：把正在看的这集摘到置顶小窗，主窗口回到列表挑片 ──
  const [detached, setDetached] = useState(false);
  const [resumeSignal, setResumeSignal] = useState(0);
  const positionRef = useRef(0);
  /** 当前位置之后还缓冲了多少秒（播放器持续写入），预取窗口按它决定深度 */
  const bufferRef = useRef(0);
  /** 起播前竞速得到的线路延迟；没竞速过就是 0（视为不慢） */
  const lineLatencyRef = useRef(0);
  const floatSupported = useRef(supportsFloatingPlayer());
  // 已经推给小窗的内容（地址 + 集），避免同一份反复重推导致小窗从头加载
  const floatPushedRef = useRef("");

  /**
   * 交给（或更新）悬浮小窗。
   * `carrySeconds` 只在「把主窗口正在播的这一集摘出去」时为真：先把位置落库，
   * 小窗 hydrate 完就能接上同一秒。换源 / 换集时不能带，否则会把旧集的位置
   * 写进新集的进度里。
   * 连播队列只带已经拿到直链的集，插件源按集解析、不进队列。
   */
  const detachToFloatingPlayer = async (
    src?: string,
    label?: string,
    carrySeconds = false,
  ) => {
    const url = src ?? streamSrc;
    const playing = label ?? playingLabel;
    if (!url || !playing) return;
    const seconds = positionRef.current;
    if (carrySeconds && seconds > 5) {
      setProgress(detail.title, playing, seconds);
      await persistProgress(detail.title, playing, seconds);
    }
    const at = findEpisodeIndex(episodes, playing);
    const queue = (at >= 0 ? episodes.slice(at + 1) : episodes.slice(1))
      .slice(0, 20)
      .filter((episode) => episode.url && !episode.url.startsWith("park://"))
      .map((episode) => ({ label: episode.label, url: episode.url }));
    // 同一集的其他线路：小窗里没有选集面板，至少让它自己能换线
    const alts = candidateLines(playing)
      .filter((line) => line.url !== url)
      .slice(0, 3)
      .map((line) => ({ label: playing, url: line.url, referer: line.referer ?? "" }));
    const opened = await openFloatingPlayer({
      src: url,
      referer: videoReferer ?? "",
      hdr: encodeExtraHeaders(videoHeaders) ?? null,
      title: detail.title,
      episode: playing,
      onTop: readFloatPinned(),
      autoNext: getSetting("auto_next", "1") !== "0",
      queue,
      alts,
    });
    if (!opened) {
      toast("打开小窗失败，当前平台可能不支持", "error");
      return;
    }
    floatPushedRef.current = `${url}::${playing}`;
    diag(
      "float",
      `推送小窗 ep="${playing}" alts=${alts.length} src=${safeUrl(url)}`,
    );
    setDetached(true);
  };

  // 小窗关闭：读回它在库里写下的位置，主窗口接着播
  useEffect(() => {
    if (!detached) return;
    const title = detail.title;
    const label = playingLabel;
    const unlisten = onFloatingPlayerClosed(async () => {
      const seconds = await fetchStoredProgress(title, label);
      if (seconds > 1) setProgress(title, label, seconds);
      setDetached(false);
      setResumeSignal((n) => n + 1);
      diag("float", `收回主窗口 at ${seconds.toFixed(1)}s ep="${label}"`);
    });
    return unlisten;
  }, [detached, detail.title, playingLabel]);

  /** 同一集在各分组（线路）下的地址；保留分组下标，竞速结果才能映射回线路 */
  const candidateLines = (
    label: string,
  ): { group: number; url: string; referer?: string }[] => {
    if (!label) return [];
    return groups
      .map((group, index) => {
        const at = findEpisodeIndex(group.episodes, label);
        const episode = at >= 0 ? group.episodes[at] : group.episodes[0];
        const url = episode?.url ?? "";
        if (!url || url.startsWith("park://")) return { group: index, url: "" };
        let referer: string | undefined;
        try {
          referer = new URL(url).origin + "/";
        } catch {
          referer = undefined;
        }
        return { group: index, url, referer };
      })
      .filter((line) => line.url);
  };

  // 起播后后台竞速：不阻塞当前播放，只为「换线路」给出更快的顺序
  useEffect(() => {
    if (!raceLines || groups.length < 2 || !playingLabel) return;
    if (!playing) return;
    const lines = candidateLines(playingLabel);
    if (lines.length < 2) return;
    const key = `${activeItem.id}::${playingLabel}::${groups.length}`;
    if (raceKeyRef.current === key) return;
    raceKeyRef.current = key;
    let cancelled = false;
    void raceMediaLines(lines).then((ranks) => {
      if (cancelled || ranks.length === 0) return;
      const order = ranks
        .filter((rank) => rank.ok)
        .map((rank) => lines[rank.index]?.group)
        .filter((group): group is number => group !== undefined);
      if (order.length > 0) {
        lineOrderRef.current = order;
        const fastest = order[0];
        if (fastest !== undefined && fastest !== activeGroup) {
          diag(
            "race",
            `本集最快线路为「${getSourceDisplayName(groups[fastest]?.source_name ?? "")}」`,
          );
        }
      }
    });
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [raceLines, playingLabel, groups.length, playing, activeGroup]);

  useEffect(() => {
    setResumeSeconds(playingLabel ? getProgress(detail.title, playingLabel) : 0);
  }, [playingLabel, detail.title]);

  const displayedEps = showAll ? episodes : episodes.slice(0, 30);

  /** 真正交给播放器的地址：插件源需等解析完成 */
  const streamSrc =
    videoUrl ?? (playing && !playing.startsWith("park://") ? playing : null);

  // 小窗接管中：一旦解析出新的播放地址就同步过去（插件源要等解析完成）。
  // 这里只能用 streamSrc，不能拿剧集列表里的地址——插件源那是 park:// 标记，
  // 小窗把它当播放源必然失败，报出来就是「所有线路都试过仍无法播放」。
  useEffect(() => {
    if (!detached || !streamSrc || !playingLabel) return;
    const key = `${streamSrc}::${playingLabel}`;
    if (floatPushedRef.current === key) return;
    void detachToFloatingPlayer(streamSrc, playingLabel);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [detached, streamSrc, playingLabel]);

  // 收藏状态（按 源 + 视频 id 判断）
  const [favorited, setFavorited] = useState(false);
  useEffect(() => {
    setFavorited(isFavorite(activeItem.source.api_url, activeItem.id));
  }, [activeItem.source.api_url, activeItem.id]);

  const toggleFavorite = () => {
    if (favorited) {
      removeFavorite(activeItem.source.api_url, activeItem.id);
      setFavorited(false);
      toast("已取消收藏", "info");
    } else {
      addFavorite({
        title: detail.title,
        poster: detail.poster,
        id: activeItem.id,
        apiUrl: activeItem.source.api_url,
        sourceName: activeItem.source.name,
      });
      setFavorited(true);
      toast("已加入收藏", "success");
    }
  };

  /**
   * 起播前择优：并发探测本集在各线路下的地址（极短预算），
   * 只有当前线路明显更慢或探测不通时才改选，避免为几十毫秒抖线路。
   */
  const pickStartLine = async (
    label: string,
    fallback: { group: number; url: string },
  ): Promise<{ group: number; url: string }> => {
    if (!raceLines || groups.length < 2) return fallback;
    const pool = candidateLines(label).slice(0, 3);
    if (pool.length < 2) return fallback;
    const ranks = await raceMediaLines(pool, PRE_RACE_BUDGET_MS);
    const at = pool.findIndex((line) => line.group === fallback.group);
    const mine = at >= 0 ? ranks.find((rank) => rank.index === at) : undefined;
    const best = ranks.find((rank) => rank.ok);
    const chosen = best ? pool[best.index] : undefined;
    const bestMs = best?.latencyMs ?? 0;
    lineLatencyRef.current = bestMs;
    if (!chosen || chosen.group === fallback.group) return fallback;
    const faster = !!mine?.ok && bestMs + 120 < mine.latencyMs;
    if (!faster && mine?.ok) return fallback;
    diag(
      "race",
      `起播选线路「${getSourceDisplayName(groups[chosen.group]?.source_name ?? "")}」 ${bestMs}ms`,
    );
    return { group: chosen.group, url: chosen.url };
  };

  // 进入详情自动播放：优先「继续观看」/ 上次看到的集（按标签/集数匹配），否则第一集。
  // 开了竞速时先用极短预算并发探测各线路，直接从最快可用的线路起播，
  // 避免点开后对着坏线路干等 12 秒首帧超时才换。
  useEffect(() => {
    if (episodes.length === 0 || playing || bootedRef.current) return;
    bootedRef.current = true;
    const resumeIdx = findEpisodeIndex(episodes, resumeEpisode);
    const target = (resumeIdx >= 0 && episodes[resumeIdx]) || episodes[0];
    const label = target.label;
    if (resumeIdx > 0) {
      toast(`已回到上次观看的「${cleanEpisodeLabel(label)}」`, "info");
    }
    // 这部剧已经在小窗里播（比如换源导致详情页重建）：主窗口继续让位，
    // 由上面的同步 effect 把新源解析出来的同一集地址推给小窗，避免出现两个画面。
    if (floatingPlays(detail.title)) {
      setPlayingLabel(label);
      setDetached(true);
      return;
    }
    let cancelled = false;
    const boot = async () => {
      const line = await pickStartLine(label, {
        group: activeGroup,
        url: target.url,
      });
      // 竞速期间用户已经手动选集，结果作废
      if (cancelled || userPickedRef.current) return;
      const eps = groups[line.group]?.episodes ?? [];
      if (line.group !== activeGroup) {
        setActiveGroup(line.group);
        setShowAll(eps.length <= 30);
        lineOrderRef.current = [line.group];
      }
      setPlayingLabel(label);
      setPlayKey((k) => k + 1);
      onPlay(line.url, label);
      // 后台预取弹幕
      if (detail?.title) {
        import("@tauri-apps/api/core").then(({ invoke }) => {
          invoke("fetch_danmaku", {
            title: detail.title,
            episodeLabel: label,
          }).catch(() => {});
        });
      }
    };
    void boot();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [episodes]);

  const handlePlay = (url: string, label: string) => {
    // 手动选集 / 立即播放下一集：取消待执行的倒计时
    clearUpNext();
    // 用户主动选集 → 起播引导与竞速结果都不再覆盖它
    userPickedRef.current = true;
    // 用户主动选集 → 这一集的每条线路都重新给一次机会，竞速结果也重新算
    triedGroupsRef.current = new Set();
    raceKeyRef.current = "";
    lineOrderRef.current = [];
    setPlayingLabel(label);
    setPlayKey((k) => k + 1);
    onPlay(url, label);
    // 后台预取弹幕（不阻塞播放）
    if (detail?.title) {
      import("@tauri-apps/api/core").then(({ invoke }) => {
        invoke("fetch_danmaku", {
          title: detail.title,
          episodeLabel: label,
        }).catch(() => {});
      });
    }
  };
  handlePlayRef.current = handlePlay;

  // ── 连播：上一集 / 下一集 / 播完自动接下一集 ──
  const [autoNext, setAutoNext] = useState(
    () => getSetting("auto_next", "1") !== "0",
  );
  useEffect(() => {
    setSetting("auto_next", autoNext ? "1" : "0");
  }, [autoNext]);

  const currentIndex = episodes.findIndex((e) => e.label === playingLabel);
  const prevEp = currentIndex > 0 ? episodes[currentIndex - 1] : null;
  const nextEp =
    currentIndex >= 0 && currentIndex < episodes.length - 1
      ? episodes[currentIndex + 1]
      : null;

  // VideoPlayer 通过 ref 取最新回调，避免因闭包过期而接到错误的下一集
  const stepRef = useRef<{
    autoNext: boolean;
    prev: EpisodeItem | null;
    next: EpisodeItem | null;
  }>({ autoNext, prev: prevEp, next: nextEp });
  stepRef.current = { autoNext, prev: prevEp, next: nextEp };

  const handleEnded = () => {
    const { autoNext: enabled, next } = stepRef.current;
    if (!enabled) return;
    if (!next) {
      toast("已经播到最后一集了", "info");
      return;
    }
    clearUpNext();
    let remaining = 5;
    setUpNext({ label: next.label, url: next.url, remaining });
    upNextTimerRef.current = window.setInterval(() => {
      remaining -= 1;
      if (remaining <= 0) {
        window.clearInterval(upNextTimerRef.current);
        upNextTimerRef.current = 0;
        setUpNext(null);
        toast(`自动连播 · ${cleanEpisodeLabel(next.label)}`, "info");
        handlePlayRef.current(next.url, next.label);
      } else {
        setUpNext((prev) => (prev ? { ...prev, remaining } : prev));
      }
    }, 1000);
  };

  /**
   * 播放器报错 / 首帧超时 / 解码黑屏：先由 core 决定本详情内是否换线路，
   * 线路穷尽后交给上层换源（同样由 core 决定候选顺序与是否允许兜底）。
   * 全部失败时保留播放器的错误遮罩，用户仍可手动重试或点右侧「播放来源」。
   */
  const handleError = async (failure?: PlayerFailureKind) => {
    if (fallingBackRef.current) return;
    clearUpNext();
    const label = playingLabel;
    triedGroupsRef.current.add(activeGroup);

    let index: number | null = null;
    try {
      const plan = await playbackLinePlan(
        activeGroup,
        groups.length,
        Array.from(triedGroupsRef.current),
        failure ?? null,
        lineOrderRef.current,
      );
      index = plan.index;
    } catch {
      // 后端不可用（网页预览）时按同一规则本地兜底
      for (let step = 1; step < groups.length; step += 1) {
        const candidate = (activeGroup + step) % groups.length;
        if (!triedGroupsRef.current.has(candidate)) {
          index = candidate;
          break;
        }
      }
    }

    if (index !== null) {
      const eps = groups[index]?.episodes ?? [];
      const epIdx = findEpisodeIndex(eps, label);
      const target = (epIdx >= 0 && eps[epIdx]) || eps[0];
      if (target) {
        triedGroupsRef.current.add(index);
        fallingBackRef.current = true;
        setActiveGroup(index);
        setShowAll(eps.length <= 30);
        setPlayingLabel(target.label);
        setPlayKey((k) => k + 1);
        onPlay(target.url, target.label);
        toast(
          `该线路无法播放，已切到「${getSourceDisplayName(groups[index].source_name)}」`,
          "info",
        );
        window.setTimeout(() => {
          fallingBackRef.current = false;
        }, 1000);
        return;
      }
    }

    if (!onFallbackSource || failure === "cancelled") return;
    fallingBackRef.current = true;
    await onFallbackSource(label, failure);
    fallingBackRef.current = false;
  };

  /** 手动重试：清空线路尝试记录，重新按顺序兜底 */
  const handleRetry = () => {
    triedGroupsRef.current = new Set();
    fallingBackRef.current = false;
  };

  // 离线下载：只把「地址 + Referer + 鉴权头」交给后端，进度由事件推回来。
  // 落盘用的是代理自己的分块缓存，所以下完的这集再点播放就是纯本地读取。
  const queueDownload = async () => {
    if (!streamSrc || !playingLabel) return;
    try {
      await downloadAdd(
        streamSrc,
        detail.title,
        playingLabel,
        videoReferer,
        videoHeaders,
      );
      toast("已加入下载队列，左下角可看进度", "success");
    } catch (error) {
      toast(error instanceof Error ? error.message : String(error), "error");
    }
  };

  // Alt + ←/→ 切集（裸方向键被 Artplayer 用于快进/音量，避免冲突）
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!e.altKey) return;
      const target =
        e.key === "ArrowRight"
          ? stepRef.current.next
          : e.key === "ArrowLeft"
            ? stepRef.current.prev
            : null;
      if (!target) return;
      e.preventDefault();
      triedGroupsRef.current = new Set();
      raceKeyRef.current = "";
      lineOrderRef.current = [];
      setPlayingLabel(target.label);
      setPlayKey((k) => k + 1);
      onPlay(target.url, target.label);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /**
   * 预取窗口：当前集开播后，按「还剩多少缓冲 + 线路延迟」决定往后预热几集。
   *
   * 深度阈值、已预取台账与失败退避全在后端（`fm_media::prefetch`），
   * 所以这里可以每个周期照常问一遍，重复地址后端自己会跳过；
   * 缓冲快见底时后端直接返回空列表，带宽优先留给正在播的这一集。
   */
  useEffect(() => {
    if (!playingLabel || episodes.length === 0) return;
    const at = episodes.findIndex((episode) => episode.label === playingLabel);
    if (at < 0) return;
    let cancelled = false;

    const pump = async () => {
      const offsets = await prefetchPlan(
        bufferRef.current * 1000,
        lineLatencyRef.current > 0 ? lineLatencyRef.current : undefined,
        episodes.length - at - 1,
      );
      for (const offset of offsets) {
        if (cancelled) return;
        const target = episodes[at + offset];
        // 插件源的播放地址需按集解析，交给播放时按需获取，不做列表预取
        if (!target?.url || target.url.startsWith("park://")) continue;
        if (target.url === playing) continue;
        let referer: string | undefined;
        try {
          referer = new URL(target.url).origin + "/";
        } catch {
          referer = undefined;
        }
        await prefetchMedia(target.url, referer, videoHeaders);
      }
    };

    void pump();
    // 水位随时间变化：养够了缓冲才值得往后多探一集，所以定时复查一次
    const timer = window.setInterval(() => void pump(), PREFETCH_TICK_MS);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [episodes, playingLabel, playing, videoHeaders]);

  const handleSourceChange = (index: number) => {
    clearUpNext();
    const prevLabel = playingLabel;
    triedGroupsRef.current.add(index);
    setActiveGroup(index);
    const newGroup = groups[index];
    const epCount = newGroup?.episodes.length ?? 0;
    setShowAll(epCount <= 30);

    if (prevLabel && newGroup) {
      const epIdx = findEpisodeIndex(newGroup.episodes, prevLabel);
      const sameEp = epIdx >= 0 ? newGroup.episodes[epIdx] : undefined;
      if (sameEp) {
        setPlayingLabel(sameEp.label);
        setPlayKey((k) => k + 1);
        onPlay(sameEp.url, sameEp.label);
        return;
      }
    }
  };

  return (
    <div
      className="app-shell relative flex h-screen w-screen flex-col overflow-hidden animate-fade-in"
      style={{ background: "var(--background)" }}
    >
      {/* ── Main content: left-right layout ── */}
      <main className="detail-main relative flex flex-1 overflow-hidden">
        {/* ── 返回按钮 ── */}
        <button
          onClick={onBack}
          className="detail-back absolute left-4 top-4 z-40 flex items-center gap-1.5 rounded-full px-3 py-2 text-[12.5px] font-medium transition-all duration-200 hover:bg-black/50 active:scale-[0.96]"
          style={{
            background: "rgba(0,0,0,0.35)",
            backdropFilter: "blur(12px)",
            WebkitBackdropFilter: "blur(12px)",
            color: "rgba(255,255,255,0.92)",
          }}
          title="返回列表（Esc）"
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
              d="M15 19l-7-7 7-7"
            />
          </svg>
          <span className="fm-back-label">返回</span>
        </button>

        {/* ── Left: Player area (flex-1 填充剩余空间) ── */}
        <div className="detail-stage flex flex-1 flex-col overflow-hidden">
          {playing && streamSrc ? (
            <div
              className="relative flex flex-1 items-center justify-center bg-black"
              style={{ zIndex: lightsOff ? 51 : undefined }}
            >
              <div className="h-full w-full max-h-full">
                <VideoPlayer
                  url={streamSrc}
                  referer={videoReferer}
                  extraHeaders={videoHeaders}
                  title={detail.title}
                  episodeLabel={playingLabel}
                  playKey={playKey}
                  pictureMode={pictureMode}
                  sharpen={sharpen}
                  keepAwake={keepAwake}
                  quality={quality}
                  introSkip={introSkip}
                  outroSkip={outroSkip}
                  danmaku={danmaku}
                  detached={detached}
                  resumeSignal={resumeSignal}
                  positionRef={positionRef}
                  bufferRef={bufferRef}
                  onEnded={handleEnded}
                  onError={(reason) => void handleError(reason)}
                  onRetry={handleRetry}
                />
              </div>
              {/* 已交给小窗：主画面让位，只留一块提示面板 */}
              {detached && (
                <div
                  className="absolute inset-0 z-50 flex flex-col items-center justify-center gap-3"
                  style={{
                    background: "rgba(0,0,0,0.86)",
                    backdropFilter: "blur(6px)",
                  }}
                >
                  <p
                    className="text-[15px] font-medium"
                    style={{ color: "rgba(255,255,255,0.78)" }}
                  >
                    正在小窗播放 ·{" "}
                    {cleanEpisodeLabel(playingLabel) || detail.title}
                  </p>
                  <p
                    className="max-w-[62%] text-center text-[11.5px] leading-relaxed"
                    style={{ color: "rgba(255,255,255,0.45)" }}
                  >
                    选集、换线路、换源都会同步到小窗；关闭小窗后进度回到这里续播。
                  </p>
                  <button
                    type="button"
                    className="mt-1 rounded-xl px-5 py-2 text-[13px] font-semibold"
                    style={{
                      background: "var(--gradient-hero)",
                      color: "#fff",
                      boxShadow: "0 12px 30px rgba(99,102,241,0.34)",
                    }}
                    onClick={() => void closeFloatingPlayer()}
                  >
                    回到主窗口播放
                  </button>
                </div>
              )}
              {/* 播放器呈现工具条：清晰度 / 画面模式 / 锐化 / 跳过 / 弹幕 / 防休眠 / 关灯
                  手机形态默认只留一颗「⋯」，展开后是右上角滚动面板（见 App.css 的 data-handheld 段） */}
              <div
                className={`fm-player-toolbar absolute right-4 top-4 z-40 flex flex-wrap items-center justify-end gap-1.5${
                  toolsOpen ? " fm-tools-open" : ""
                }`}
              >
                <button
                  type="button"
                  className="fm-player-tool-btn fm-tool-toggle"
                  aria-expanded={toolsOpen}
                  aria-label={toolsOpen ? "收起播放设置" : "展开播放设置"}
                  onClick={() => setToolsOpen((v) => !v)}
                  title="播放设置：清晰度 / 画面 / 增强 / 跳过 / 弹幕 / 下载"
                >
                  {toolsOpen ? "收起" : "⋯"}
                </button>
                <button
                  type="button"
                  className="fm-player-tool-btn"
                  onClick={cycleQuality}
                  title="切换清晰度：自动 / 1080P / 720P / 480P / 兼容（HLS 流生效）"
                >
                  清晰度 · {qualityLabel(quality)}
                </button>
                <button
                  type="button"
                  className="fm-player-tool-btn"
                  onClick={cyclePictureMode}
                  title={`画面模式：${PICTURE_MODE_META[pictureMode].hint}`}
                >
                  画面 · {PICTURE_MODE_META[pictureMode].label}
                </button>
                <div className="relative">
                  <button
                    type="button"
                    className="fm-player-tool-btn"
                    aria-pressed={sharpen > 0}
                    onClick={() => setEnhanceOpen((v) => !v)}
                    title="画质增强（锐化只影响播放画面，不改动源文件）"
                  >
                    增强{sharpen > 0 ? ` · ${sharpen}%` : ""}
                  </button>
                  {enhanceOpen && (
                    <div className="fm-player-popover absolute right-0 top-full mt-2 w-[220px] rounded-xl p-3">
                      <div className="flex items-center justify-between text-[11.5px] font-medium">
                        <span>锐化强度</span>
                        <output>{sharpen}%</output>
                      </div>
                      <input
                        type="range"
                        min={0}
                        max={100}
                        step={5}
                        value={sharpen}
                        onChange={(event) =>
                          changeSharpen(Number(event.target.value))
                        }
                        className="mt-2 w-full accent-indigo-400"
                        aria-label="锐化强度"
                      />
                      <p className="mt-1 text-[11px] leading-relaxed opacity-70">
                        0 为关闭；只增强播放画面，下载文件保持原画。
                      </p>
                    </div>
                  )}
                </div>
                <div className="relative">
                  <button
                    type="button"
                    className="fm-player-tool-btn"
                    aria-pressed={introSkip > 0 || outroSkip > 0}
                    onClick={() => setSkipOpen((v) => !v)}
                    title="按剧设置片头/片尾秒数，播放时自动跳过"
                  >
                    跳过
                    {introSkip > 0 || outroSkip > 0
                      ? ` · ${introSkip}/${outroSkip}s`
                      : ""}
                  </button>
                  {skipOpen && (
                    <div className="fm-player-popover absolute right-0 top-full mt-2 w-[240px] rounded-xl p-3">
                      <div className="flex items-center justify-between gap-2 text-[11.5px] font-medium">
                        <label className="flex flex-1 flex-col gap-1">
                          <span>片头（秒）</span>
                          <input
                            type="number"
                            min={0}
                            max={SKIP_MAX_SECONDS}
                            step={1}
                            value={introSkip}
                            onChange={(event) =>
                              changeSkip("intro", Number(event.target.value))
                            }
                            className="w-full rounded-md bg-white/10 px-2 py-1 text-[12px] text-white outline-none"
                            aria-label="片头跳过秒数"
                          />
                        </label>
                        <label className="flex flex-1 flex-col gap-1">
                          <span>片尾（秒）</span>
                          <input
                            type="number"
                            min={0}
                            max={SKIP_MAX_SECONDS}
                            step={1}
                            value={outroSkip}
                            onChange={(event) =>
                              changeSkip("outro", Number(event.target.value))
                            }
                            className="w-full rounded-md bg-white/10 px-2 py-1 text-[12px] text-white outline-none"
                            aria-label="片尾跳过秒数"
                          />
                        </label>
                      </div>
                      <p className="mt-2 text-[11px] leading-relaxed opacity-70">
                        0 为不跳过；按剧记忆，最多 {SKIP_MAX_SECONDS}s。片头仅在从开头起播时跳过，片尾到达时自动连播下一集。
                      </p>
                    </div>
                  )}
                </div>
                <div className="relative">
                  <button
                    type="button"
                    className="fm-player-tool-btn"
                    aria-pressed={danmaku.visible}
                    onClick={() => setDanmakuOpen((v) => !v)}
                    title="弹幕设置：显示、透明度、字号、滚动速度、屏蔽词"
                  >
                    弹幕{danmaku.visible ? "" : " · 关"}
                  </button>
                  {danmakuOpen && (
                    <div className="fm-player-popover absolute right-0 top-full mt-2 w-[260px] rounded-xl p-3">
                      <label className="flex items-center justify-between text-[11.5px] font-medium">
                        <span>显示弹幕</span>
                        <input
                          type="checkbox"
                          checked={danmaku.visible}
                          onChange={(event) =>
                            changeDanmaku({ visible: event.target.checked })
                          }
                          className="accent-indigo-400"
                          aria-label="显示弹幕"
                        />
                      </label>
                      <div className="mt-2 flex items-center justify-between text-[11.5px] font-medium">
                        <span>透明度</span>
                        <output>{Math.round(danmaku.opacity * 100)}%</output>
                      </div>
                      <input
                        type="range"
                        min={0.1}
                        max={1}
                        step={0.05}
                        value={danmaku.opacity}
                        onChange={(event) =>
                          changeDanmaku({ opacity: Number(event.target.value) })
                        }
                        className="mt-1 w-full accent-indigo-400"
                        aria-label="弹幕透明度"
                      />
                      <div className="mt-2 flex items-center justify-between text-[11.5px] font-medium">
                        <span>字号</span>
                        <output>{danmaku.fontSize}px</output>
                      </div>
                      <input
                        type="range"
                        min={12}
                        max={48}
                        step={1}
                        value={danmaku.fontSize}
                        onChange={(event) =>
                          changeDanmaku({ fontSize: Number(event.target.value) })
                        }
                        className="mt-1 w-full accent-indigo-400"
                        aria-label="弹幕字号"
                      />
                      <div className="mt-2 flex items-center justify-between text-[11.5px] font-medium">
                        <span>滚动时长（越小越快）</span>
                        <output>{danmaku.speed}s</output>
                      </div>
                      <input
                        type="range"
                        min={1}
                        max={10}
                        step={1}
                        value={danmaku.speed}
                        onChange={(event) =>
                          changeDanmaku({ speed: Number(event.target.value) })
                        }
                        className="mt-1 w-full accent-indigo-400"
                        aria-label="弹幕滚动时长"
                      />
                      <div className="mt-2 text-[11.5px] font-medium">
                        屏蔽词（逗号或换行分隔）
                      </div>
                      <textarea
                        rows={2}
                        value={danmakuBlockText}
                        placeholder="如：广告, 剧透"
                        onChange={(event) => {
                          const raw = event.target.value;
                          setDanmakuBlockText(raw);
                          changeDanmaku({ blocklist: parseBlocklist(raw) });
                        }}
                        className="mt-1 w-full resize-none rounded-md bg-white/10 px-2 py-1 text-[12px] text-white outline-none"
                        aria-label="弹幕屏蔽词"
                      />
                    </div>
                  )}
                </div>
                <button
                  type="button"
                  className="fm-player-tool-btn"
                  aria-pressed={raceLines}
                  onClick={toggleRaceLines}
                  disabled={groups.length < 2}
                  title={
                    groups.length < 2
                      ? "本剧只有一条线路，无需竞速"
                      : raceLines
                        ? "起播后并发探测各线路，失败时优先切到最快的可用线路"
                        : "已关闭多线路竞速，失败时按列表顺序换线"
                  }
                >
                  竞速
                </button>
                {floatSupported.current && (
                  <button
                    type="button"
                    className="fm-player-tool-btn"
                    aria-pressed={detached}
                    onClick={() => {
                      if (detached) void closeFloatingPlayer();
                      else void detachToFloatingPlayer(undefined, undefined, true);
                    }}
                    title={
                      detached
                        ? "关闭小窗，回到主窗口播放"
                        : "把这一集摘到置顶小窗：主窗口可以继续挑片、选集会自动同步"
                    }
                  >
                    小窗
                  </button>
                )}
                {isTauri() && (
                  <button
                    type="button"
                    className="fm-player-tool-btn"
                    onClick={() => void queueDownload()}
                    disabled={!streamSrc || !playingLabel}
                    title={
                      !streamSrc
                        ? "等这一集解析出播放地址后才能下载"
                        : "把这集存到本地磁盘：边看边缓存，下完可以导出成文件、断网也能看"
                    }
                  >
                    下载
                  </button>
                )}
                <button
                  type="button"
                  className="fm-player-tool-btn"
                  aria-pressed={keepAwake}
                  onClick={toggleKeepAwake}
                  title={keepAwake ? "播放时阻止系统休眠（点击关闭）" : "已关闭防休眠"}
                >
                  防休眠
                </button>
                <button
                  type="button"
                  className="fm-player-tool-btn"
                  aria-pressed={lightsOff}
                  onClick={() => setLightsOff((v) => !v)}
                  title={lightsOff ? "退出关灯模式" : "关灯模式：压暗周围界面，只留播放画面"}
                >
                  关灯
                </button>
              </div>
              {/* 下一集倒计时浮层：播完先给 5 秒反悔时间，再自动连播 */}
              {upNext && (
                <div
                  className="fm-upnext absolute bottom-24 right-6 z-30 w-[264px] rounded-2xl p-4"
                  style={{
                    background: "rgba(18,18,26,0.88)",
                    backdropFilter: "blur(16px)",
                    WebkitBackdropFilter: "blur(16px)",
                    border: "1px solid rgba(255,255,255,0.12)",
                    boxShadow: "0 18px 48px rgba(0,0,0,0.5)",
                  }}
                >
                  <div className="flex items-center justify-between">
                    <span
                      className="text-[11px] font-medium uppercase tracking-wider"
                      style={{ color: "rgba(255,255,255,0.55)" }}
                    >
                      即将播放下一集
                    </span>
                    <span
                      className="flex h-8 w-8 items-center justify-center rounded-full text-[13px] font-bold text-white"
                      style={{ background: "var(--gradient-hero)" }}
                    >
                      {upNext.remaining}
                    </span>
                  </div>
                  <p className="mt-2 text-[15px] font-semibold text-white">
                    {cleanEpisodeLabel(upNext.label)}
                  </p>
                  <p
                    className="mt-0.5 text-[11.5px]"
                    style={{ color: "rgba(255,255,255,0.5)" }}
                  >
                    {upNext.remaining} 秒后自动连播
                  </p>
                  <div className="mt-3 flex items-center gap-2">
                    <button
                      onClick={() => handlePlay(upNext.url, upNext.label)}
                      className="flex-1 rounded-lg py-1.5 text-[12px] font-semibold text-white transition-all active:scale-[0.97]"
                      style={{ background: "var(--gradient-hero)" }}
                    >
                      立即播放
                    </button>
                    <button
                      onClick={clearUpNext}
                      className="rounded-lg px-3 py-1.5 text-[12px] font-medium transition-colors hover:bg-white/10"
                      style={{
                        border: "1px solid rgba(255,255,255,0.18)",
                        color: "rgba(255,255,255,0.75)",
                      }}
                    >
                      取消
                    </button>
                  </div>
                </div>
              )}
            </div>
          ) : playing && videoResolving ? (
            <div className="flex flex-1 flex-col items-center justify-center gap-3 bg-black">
              <div
                className="h-8 w-8 animate-spin rounded-full border-2 border-t-transparent"
                style={{ borderColor: "rgba(255,255,255,0.4)" }}
              />
              <span
                className="text-[13px]"
                style={{ color: "rgba(255,255,255,0.55)" }}
              >
                正在获取播放地址...
              </span>
            </div>
          ) : (
            <div
              className="relative flex flex-1 items-center justify-center overflow-hidden"
              style={{
                background:
                  "radial-gradient(620px 360px at 50% 0%, rgba(99,102,241,0.18), transparent 70%), #050508",
              }}
            >
              <div className="flex flex-col items-center gap-4">
                <div
                  className="flex h-16 w-16 items-center justify-center rounded-full transition-transform hover:scale-105"
                  style={{
                    background: "rgba(255,255,255,0.12)",
                    backdropFilter: "blur(12px)",
                  }}
                >
                  <svg
                    className="ml-1 h-7 w-7"
                    fill="currentColor"
                    viewBox="0 0 24 24"
                    style={{ color: "rgba(255,255,255,0.8)" }}
                  >
                    <path d="M8 5v14l11-7z" />
                  </svg>
                </div>
                <p
                  className="text-[14px] font-medium"
                  style={{ color: "rgba(255,255,255,0.45)" }}
                >
                  选择剧集开始播放
                </p>
              </div>
            </div>
          )}
        </div>

        {/* ── Drawer toggle button (absolute 覆盖在播放器上) ── */}
        <button
          onClick={() => setDrawerOpen((v) => !v)}
          className="drawer-toggle group absolute z-30 flex items-center justify-center rounded-l-md transition-all duration-300"
          style={{
            height: 64,
            top: "50%",
            transform: "translateY(-50%)",
            right: drawerOpen ? "var(--drawer-w, 300px)" : 0,
            background: "rgba(20,20,28,0.78)",
            backdropFilter: "blur(12px)",
            WebkitBackdropFilter: "blur(12px)",
            color: "var(--text-tertiary)",
            borderLeft: "1px solid var(--border)",
            boxShadow: drawerOpen ? "-2px 0 12px rgba(0,0,0,0.3)" : "none",
            opacity: drawerOpen ? 0.6 : 0.4,
          }}
          onMouseEnter={(e) => (e.currentTarget.style.opacity = "1")}
          onMouseLeave={(e) =>
            (e.currentTarget.style.opacity = drawerOpen ? "0.6" : "0.4")
          }
          title={drawerOpen ? "收起侧栏" : "展开侧栏"}
        >
          <svg
            className="h-4 w-4 transition-transform duration-300"
            style={{
              transform: drawerOpen ? "rotate(180deg)" : "rotate(0deg)",
            }}
            fill="none"
            stroke="currentColor"
            viewBox="0 0 24 24"
          >
            <path
              strokeLinecap="round"
              strokeLinejoin="round"
              strokeWidth={2}
              d="M9 5l7 7-7 7"
            />
          </svg>
          <span className="drawer-toggle-label">选集</span>
        </button>

        {/* ── Right: Info drawer ── */}
        <div
          className="flex flex-col overflow-hidden transition-all duration-400 ease-[cubic-bezier(0.16,1,0.3,1)] glass-drawer"
          style={{
            width: drawerOpen ? "var(--drawer-w, 300px)" : 0,
            minWidth: drawerOpen ? "var(--drawer-w, 300px)" : 0,
            opacity: drawerOpen ? 1 : 0,
            visibility: drawerOpen ? "visible" : "hidden",
          }}
        >
          <div
            className="flex-1 overflow-y-auto stagger-enter"
            style={{
              padding: drawerOpen ? 20 : 0,
              minWidth: 300,
            }}
          >
            {/* ── Cover + Title row ── */}
            <div className="mb-4 flex items-start gap-4">
              {detail.poster && (
                <div
                  className="shrink-0"
                  style={{ filter: "drop-shadow(0 8px 24px rgba(0,0,0,0.45))" }}
                >
                  <ProxiedImg
                    src={detail.poster}
                    alt={detail.title}
                    title={detail.title}
                    className="h-24 w-[72px] rounded-lg object-cover"
                  />
                </div>
              )}
              <div className="min-w-0 flex-1">
                <h1
                  className="text-[20px] font-bold leading-tight tracking-tight"
                  style={{ color: "var(--foreground)" }}
                >
                  {detail.title}
                </h1>
                {/* Badges */}
                <div className="mt-2 flex flex-wrap items-center gap-2">
                  <span
                    className="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-semibold"
                    style={{
                      background: "var(--blue-bg)",
                      color: "var(--blue)",
                      border: "1px solid var(--blue-border)",
                      boxShadow: "var(--blue-shadow)",
                    }}
                  >
                    <svg
                      className="h-3 w-3"
                      fill="currentColor"
                      viewBox="0 0 24 24"
                    >
                      <path d="M19.615 3.184c-3.604-.246-11.631-.245-15.23 0C.488 3.45.029 5.804 0 12c.029 6.185.484 8.549 4.385 8.816 3.6.245 11.626.246 15.23 0C23.512 20.55 23.971 18.196 24 12c-.029-6.185-.484-8.549-4.385-8.816zM9 16V8l8 4-8 4z" />
                    </svg>
                    {getSourceDisplayName(detail.source_name)}
                  </span>
                  {episodes.length > 0 && (
                    <span
                      className="rounded-full px-2 py-0.5 text-[11px] font-medium"
                      style={{
                        background: "var(--secondary)",
                        color: "var(--muted-foreground)",
                      }}
                    >
                      {episodes.length} 集
                    </span>
                  )}
                  <button
                    onClick={toggleFavorite}
                    className="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium transition-all duration-200 active:scale-[0.96]"
                    style={{
                      background: favorited ? "var(--blue-bg)" : "var(--secondary)",
                      color: favorited ? "var(--blue)" : "var(--muted-foreground)",
                      border: `1px solid ${favorited ? "var(--blue-border)" : "transparent"}`,
                    }}
                    title={favorited ? "取消收藏" : "加入收藏"}
                  >
                    {favorited ? "★ 已收藏" : "☆ 收藏"}
                  </button>
                </div>
              </div>
            </div>

            {/* Description */}
            {detail.description && (
              <p
                className="mb-4 text-[13px] leading-relaxed line-clamp-3"
                style={{ color: "var(--muted-foreground)" }}
              >
                {detail.description.replace(/<[^>]+>/g, "")}
              </p>
            )}

            {/* 续播提示：当前集存在上次进度时告知用户已自动续播 */}
            {resumeSeconds > 0 && playingLabel && (
              <div
                className="mb-4 flex items-center gap-2 rounded-lg px-3 py-2 text-[12px] font-medium"
                style={{
                  background: "var(--blue-bg)",
                  color: "var(--blue)",
                  border: "1px solid var(--blue-border)",
                }}
              >
                <svg
                  className="h-3.5 w-3.5 shrink-0"
                  fill="none"
                  stroke="currentColor"
                  viewBox="0 0 24 24"
                >
                  <path
                    strokeLinecap="round"
                    strokeLinejoin="round"
                    strokeWidth={2}
                    d="M12 8v4l3 2m6-2a9 9 0 11-18 0 9 9 0 0118 0z"
                  />
                </svg>
                上次看到 {cleanEpisodeLabel(playingLabel)} ·{" "}
                {formatClock(resumeSeconds)}，已为你续播
              </div>
            )}

            {/* ── 来源选择（多源同片） ── */}
            {candidates.length > 1 && (
              <div className="mb-4">
                <div className="mb-2 flex items-center gap-2">
                  <div
                    className="h-[14px] w-[2px] rounded-full"
                    style={{ background: "var(--primary)" }}
                  />
                  <span
                    className="text-[12px] font-semibold uppercase tracking-wider"
                    style={{ color: "var(--text-secondary)" }}
                  >
                    播放来源
                  </span>
                  {switching && (
                    <span
                      className="text-[11px]"
                      style={{ color: "var(--text-tertiary)" }}
                    >
                      切换中...
                    </span>
                  )}
                </div>
                <div className="flex flex-wrap gap-2">
                  {candidates.map((cand) => {
                    const isActive =
                      cand.source.api_url === activeItem.source.api_url &&
                      cand.id === activeItem.id;
                    return (
                      <button
                        key={`${cand.source.api_url}-${cand.id}`}
                        disabled={isActive || switching}
                        onClick={() => onSwitchSource(cand)}
                        className="rounded-full px-3 py-1.5 text-[12px] font-medium transition-all duration-200 disabled:cursor-default active:scale-[0.97]"
                        style={{
                          background: isActive
                            ? "var(--primary)"
                            : "var(--secondary)",
                          color: isActive ? "#fff" : "var(--text-secondary)",
                        }}
                        title={cand.source.name}
                      >
                        {cand.source.name}
                        {cand.episodes.length > 0
                          ? ` · ${cand.episodes.length}集`
                          : ""}
                      </button>
                    );
                  })}
                </div>
              </div>
            )}

            {/* ── 来源 dropdown ── */}
            {groups.length > 1 && (
              <div className="mb-4">
                <div className="mb-2 flex items-center gap-2">
                  <div
                    className="h-[14px] w-[2px] rounded-full"
                    style={{ background: "var(--primary)" }}
                  />
                  <span
                    className="text-[12px] font-semibold uppercase tracking-wider"
                    style={{ color: "var(--text-secondary)" }}
                  >
                    播放分组
                  </span>
                </div>
                <select
                  value={activeGroup}
                  onChange={(e) => handleSourceChange(Number(e.target.value))}
                  className="w-full rounded-lg px-3 py-2 text-[13px] font-medium outline-none transition-all duration-200"
                  style={{
                    border: "1px solid var(--border)",
                    background: "var(--card)",
                    color: "var(--foreground)",
                    boxShadow: "var(--shadow-3d-sm)",
                  }}
                >
                  {groups.map((g, i) => (
                    <option key={g.source_name} value={i}>
                      {getSourceDisplayName(g.source_name)} ({g.episodes.length}{" "}
                      集)
                    </option>
                  ))}
                </select>
              </div>
            )}

            {/* ── 连播控制 ── */}
            {episodes.length > 0 && (
              <div className="mb-3 flex items-center gap-2">
                <StepButton
                  disabled={!prevEp}
                  onClick={() => prevEp && handlePlay(prevEp.url, prevEp.label)}
                  label="上一集"
                  direction="prev"
                />
                <StepButton
                  disabled={!nextEp}
                  onClick={() => nextEp && handlePlay(nextEp.url, nextEp.label)}
                  label="下一集"
                  direction="next"
                />
                <button
                  onClick={() => {
                    // 关闭自动连播时，取消正在倒计时的下一集
                    if (autoNext) clearUpNext();
                    setAutoNext((v) => !v);
                  }}
                  className="ml-auto flex items-center gap-1.5 rounded-full px-2.5 py-1 text-[11.5px] font-medium transition-all duration-200 active:scale-[0.96]"
                  style={{
                    border: `1px solid ${autoNext ? "var(--blue-border)" : "var(--border)"}`,
                    background: autoNext ? "var(--blue-bg)" : "var(--card)",
                    color: autoNext ? "var(--blue)" : "var(--text-tertiary)",
                  }}
                  title="播完自动接下一集（Alt + ←/→ 可手动切集）"
                >
                  <span
                    className="inline-flex h-3 w-3 items-center justify-center rounded-full text-[9px]"
                    style={{
                      background: autoNext ? "var(--blue)" : "var(--border)",
                      color: "#fff",
                    }}
                  >
                    {autoNext ? "✓" : ""}
                  </span>
                  自动连播
                </button>
              </div>
            )}

            {/* Episode Grid */}
            <EpisodeGrid
              episodes={episodes}
              displayedEps={displayedEps}
              playing={playing}
              playingLabel={playingLabel}
              progressFor={(label) => getProgress(detail.title, label)}
              showAll={showAll}
              onPlay={handlePlay}
              onToggleShowAll={() => setShowAll(!showAll)}
            />
          </div>
        </div>
      </main>
      {/* 关灯模式遮罩：压暗周围界面，点击任意空白处或再次点「关灯」退出 */}
      <div
        className="fm-lights-overlay"
        style={{
          opacity: lightsOff ? 1 : 0,
          pointerEvents: lightsOff ? "auto" : "none",
        }}
        onClick={() => {
          if (lightsOff) setLightsOff(false);
        }}
        aria-hidden={!lightsOff}
      />
    </div>
  );
}

function StepButton({
  disabled,
  onClick,
  label,
  direction,
}: {
  disabled: boolean;
  onClick: () => void;
  label: string;
  direction: "prev" | "next";
}) {
  return (
    <button
      onClick={onClick}
      disabled={disabled}
      className="flex items-center gap-1 rounded-full px-2.5 py-1 text-[11.5px] font-medium transition-all duration-200 disabled:cursor-default disabled:opacity-45 active:scale-[0.96]"
      style={{
        border: "1px solid var(--border)",
        background: "var(--card)",
        color: "var(--foreground)",
        boxShadow: "var(--shadow-3d-sm)",
      }}
    >
      <svg
        className="h-3 w-3"
        fill="none"
        stroke="currentColor"
        viewBox="0 0 24 24"
      >
        <path
          strokeLinecap="round"
          strokeLinejoin="round"
          strokeWidth={2.2}
          d={direction === "prev" ? "M15 19l-7-7 7-7" : "M9 5l7 7-7 7"}
        />
      </svg>
      {label}
    </button>
  );
}
