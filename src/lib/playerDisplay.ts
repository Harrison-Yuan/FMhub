// ═══════════════════════════════════════════════════════════════════════════════
// 播放画面呈现：铺放模式 / 锐化强度 / 失败分类
//
// 纯函数与常量，便于组件与测试共用；不引入任何渲染依赖。
// ═══════════════════════════════════════════════════════════════════════════════

export type PictureMode = "fit" | "cover" | "stretch" | "ambient" | "width";

export const PICTURE_MODES: readonly PictureMode[] = [
  "fit",
  "cover",
  "stretch",
  "ambient",
  "width",
];

export const PICTURE_MODE_META: Record<
  PictureMode,
  { label: string; hint: string }
> = {
  fit: {
    label: "适应",
    hint: "完整显示，随窗口缩放（默认）。",
  },
  cover: {
    label: "铺满",
    hint: "等比放大铺满播放器，消除黑边，边缘可能少量裁剪。",
  },
  stretch: {
    label: "拉伸",
    hint: "不裁切，直接拉满整个播放区域，适合微黑边横屏剧。",
  },
  ambient: {
    label: "氛围",
    hint: "主画面完整显示，周围用实时模糊画面铺满，适合大窗看竖屏剧。",
  },
  width: {
    label: "宽度",
    hint: "按宽度显示，上下可能裁剪。",
  },
};

export function normalizePictureMode(value: string | null | undefined): PictureMode {
  return (PICTURE_MODES as readonly string[]).includes(value ?? "")
    ? (value as PictureMode)
    : "fit";
}

export function nextPictureMode(current: PictureMode): PictureMode {
  const index = PICTURE_MODES.indexOf(current);
  return PICTURE_MODES[(index + 1) % PICTURE_MODES.length];
}

/** 按剧记忆画面模式所用的设置 key */
export function pictureModeSettingKey(title: string): string {
  return `picture_mode::${title}`;
}

/** 3×3 锐化卷积核（强度 0–100，0 表示关闭） */
export function sharpenKernel(strength: number): number[] {
  const safe = Number.isFinite(strength)
    ? Math.max(0, Math.min(100, strength))
    : 0;
  const amount = (safe / 100) * 0.7;
  return [0, -amount, 0, -amount, 1 + 4 * amount, -amount, 0, -amount, 0];
}

/** 播放器上报给兜底状态机的失败类型（与 fm-core::playback::FailureKind 对齐） */
export type PlayerFailureKind =
  | "cancelled"
  | "decode"
  | "timeout"
  | "network"
  | "media"
  | "rejected"
  | "unknown";
