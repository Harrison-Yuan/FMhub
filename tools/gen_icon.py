#!/usr/bin/env python3
"""生成「FM」品牌图标（零第三方依赖，仅用 macOS 自带 sips / iconutil）。

设计：圆角方形 + 对角三色渐变（蓝 → 靛 → 紫）+ 居中白色 FM 字母。
FM 是产品名，也是 Frequency Modulation 的缩写——调频、选台、找内容，
正好对应这个应用「在多源之间调到想看的那一路」。
配色取自应用内 --primary(#007aff) → #5856d6 → #bf5af2 的品牌渐变，
与首页标题的字色同源，图标与界面是一套东西。

- 大尺寸：圆角方形占画布 80.5%（四周留白），符合 macOS Big Sur 图标规范，
  避免在 Dock / 桌面上视觉尺寸大于系统应用图标。
- 小尺寸：留白收紧、笔画加粗，否则 16px 下 FM 会缩成一团灰块。
- Windows 磁贴（Square*Logo）：满版不留意白，圆角收紧，贴合 tile 规范。

每个尺寸都按矢量独立重绘（SDF 抗锯齿），而不是从 1024 缩放，
所以 Windows 任务栏 / 开始菜单 / 高 DPI 下都保持锐利。

产出（相对仓库根目录）：
- src-tauri/icons/icon.png        1024x1024 RGBA，dev 窗口 / Linux 打包
- src-tauri/icons/icon.ico        16/24/32/48/64/128/256 多尺寸，Windows exe 与安装包
- src-tauri/icons/icon.icns       macOS 应用与 DMG 图标（16~1024 全尺寸）
- src-tauri/icons/{32x32,128x128,128x128@2x}.png   tauri.conf.json 声明的尺寸
- src-tauri/icons/Square*Logo.png  Windows 磁贴
- public/app-icon.svg             浏览器 / WebView favicon（与位图同一套几何）

可重复执行，直接覆盖旧图标。用法：python3 tools/gen_icon.py
"""
import math
import os
import shutil
import struct
import subprocess
import tempfile
import time
import zlib

SIZE = 1024
CONTENT_RATIO = 0.805         # 内容（圆角方形）边长 / 画布边长，四周留白
CORNER_RATIO = 0.2255         # 圆角半径 / 内容边长
STROKE_RATIO = 0.055          # 字母笔画半宽 / 内容边长（两个字母要更细）

# 小尺寸专用版式：留白收紧 + 笔画加粗。阈值按「图标实际显示像素」定，
# 48px 起留白就足够，不需要再收紧。
SMALL_CONTENT_RATIO = 0.94
SMALL_STROKE_RATIO = 0.072
SMALL_SIZE_LIMIT = 47

# Windows 磁贴：满版 + 小圆角
TILE_CORNER_RATIO = 0.055

STOPS = [                     # 对角渐变色标
    (0.00, (10, 132, 255)),   # #0A84FF
    (0.52, (88, 86, 214)),    # #5856D6
    (1.00, (191, 90, 242)),   # #BF5AF2
]

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ICONS = os.path.join(ROOT, "src-tauri", "icons")
ICON_PNG = os.path.join(ICONS, "icon.png")
ICON_ICNS = os.path.join(ICONS, "icon.icns")
ICON_ICO = os.path.join(ICONS, "icon.ico")
FAVICON_SVG = os.path.join(ROOT, "public", "app-icon.svg")

# ICO 内各尺寸独立渲染；256 用 PNG 内嵌，其余用 BMP 兼容旧 shell
ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]
# tauri.conf.json 里声明的 PNG 尺寸
PNG_SIZES = [32, 128, 256]
# Windows Store 磁贴
TILE_SIZES = [30, 44, 71, 89, 107, 142, 150, 284, 310]


def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def gradient(t: float):
    t = 0.0 if t < 0 else 1.0 if t > 1 else t
    for i in range(len(STOPS) - 1):
        t0, c0 = STOPS[i]
        t1, c1 = STOPS[i + 1]
        if t <= t1:
            u = 0.0 if t1 <= t0 else (t - t0) / (t1 - t0)
            return (lerp(c0[0], c1[0], u), lerp(c0[1], c1[1], u), lerp(c0[2], c1[2], u))
    return STOPS[-1][1]


def rounded_rect_sdf(px: float, py: float, half: float, r: float) -> float:
    qx = abs(px) - half + r
    qy = abs(py) - half + r
    ax = qx if qx > 0 else 0.0
    ay = qy if qy > 0 else 0.0
    return math.sqrt(ax * ax + ay * ay) + min(max(qx, qy), 0.0) - r


def segment_sdf(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    vx = bx - ax
    vy = by - ay
    denom = vx * vx + vy * vy
    if denom == 0.0:
        t = 0.0
    else:
        t = ((px - ax) * vx + (py - ay) * vy) / denom
        t = 0.0 if t < 0 else 1.0 if t > 1 else t
    dx = px - (ax + vx * t)
    dy = py - (ay + vy * t)
    return math.sqrt(dx * dx + dy * dy)


def glyph_points(content: float):
    """FM 两个字母的笔画端点，以内容中心为原点，y 轴向下。

    每个字母由若干条圆头线段构成（与位图渲染共用 SDF 线段距离），
    这样任意尺寸都是矢量重绘，16px 下也不会糊成一团。
    """
    top = -0.200 * content
    bot = 0.200 * content
    stem_l = -0.315 * content
    bar_top = -0.120 * content
    bar_mid = -0.160 * content
    m_left = 0.060 * content
    m_right = 0.315 * content
    m_apex_x = 0.188 * content
    m_apex_y = 0.055 * content
    return [
        # F：竖 + 上横 + 中横
        ((stem_l, top), (stem_l, bot)),
        ((stem_l, top), (bar_top, top)),
        ((stem_l, 0.0), (bar_mid, 0.0)),
        # M：两竖 + 中间下折
        ((m_left, top), (m_left, bot)),
        ((m_right, top), (m_right, bot)),
        ((m_left, top), (m_apex_x, m_apex_y)),
        ((m_apex_x, m_apex_y), (m_right, top)),
    ]


def render(size: int, small=None, tile=False) -> bytearray:
    # 小尺寸收紧留白、加粗笔画，保证 16px 下人字仍可辨认。
    # small 默认按画布像素判断；生成 icns 的 @2x 档时会显式按逻辑 pt 传入，
    # 避免同一个逻辑尺寸的 retina 档与普通档版式不一致。
    if small is None:
        small = size <= SMALL_SIZE_LIMIT
    if tile:
        content_ratio, stroke_ratio, corner_ratio = 1.0, 0.062, TILE_CORNER_RATIO
    elif small:
        content_ratio, stroke_ratio, corner_ratio = SMALL_CONTENT_RATIO, SMALL_STROKE_RATIO, CORNER_RATIO
    else:
        content_ratio, stroke_ratio, corner_ratio = CONTENT_RATIO, STROKE_RATIO, CORNER_RATIO

    content = size * content_ratio
    pad = (size - content) / 2.0
    center = size / 2.0
    half = content / 2.0
    radius = corner_ratio * content
    stroke = stroke_ratio * content
    segments = glyph_points(content)

    # 左上柔光中心
    lx, ly = -0.26 * content, -0.30 * content
    light_r = 0.95 * content

    rows = bytearray()
    px_scale = 1.0 / (2.0 * (content - 1)) if content > 1 else 1.0
    inv_content = 1.0 / content

    for y in range(size):
        rows.append(0)  # PNG filter type: None
        cy = y + 0.5 - center
        yn = ((y + 0.5) - pad) * inv_content
        yn = 0.0 if yn < 0.0 else 1.0 if yn > 1.0 else yn
        for x in range(size):
            cx = x + 0.5 - center

            sd = rounded_rect_sdf(cx, cy, half - 0.5, radius)
            acov = 0.5 - sd
            if acov <= 0.0:
                rows.extend((0, 0, 0, 0))
                continue
            if acov > 1.0:
                acov = 1.0

            # 对角渐变（按内容区域归一化）
            r, g, b = gradient((x - pad + y - pad) * px_scale)

            # 左上柔光（提升高级质感）
            dx = cx - lx
            dy = cy - ly
            light = 1.0 - math.sqrt(dx * dx + dy * dy) / light_r
            if light > 0.0:
                light = light * light * 0.16
                r += (255.0 - r) * light
                g += (255.0 - g) * light
                b += (255.0 - b) * light

            # FM 字母（多条圆头线段取最近距离）
            d = None
            for (ax, ay), (bx, by) in segments:
                seg = segment_sdf(cx, cy, ax, ay, bx, by)
                if d is None or seg < d:
                    d = seg
            cov = 0.5 + stroke - d
            if cov > 0.0:
                if cov > 1.0:
                    cov = 1.0
                # 白色向下略微偏冷，避免死白贴在渐变上发飘
                cr = lerp(255.0, 236.0, yn)
                cg = lerp(255.0, 240.0, yn)
                cb = 255.0
                r = r * (1.0 - cov) + cr * cov
                g = g * (1.0 - cov) + cg * cov
                b = b * (1.0 - cov) + cb * cov

            rows.extend((
                int(r + 0.5) if r < 255 else 255,
                int(g + 0.5) if g < 255 else 255,
                int(b + 0.5) if b < 255 else 255,
                int(acov * 255.0 + 0.5),
            ))
    return rows


def png_bytes(size: int, raw: bytes) -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        return (struct.pack(">I", len(data)) + tag + data
                + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF))

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", ihdr)
            + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
            + chunk(b"IEND", b""))


def write_png(path: str, size: int, raw: bytes) -> None:
    with open(path, "wb") as f:
        f.write(png_bytes(size, raw))


def bmp_image(size: int, raw: bytes) -> bytes:
    """把 render() 的 RGBA 行数据转成 ICO 用的 32bpp DIB（bottom-up + AND mask）。

    小尺寸用 BMP 而不是内嵌 PNG：资源管理器、快捷方式、部分 shell 组件
    对 24/48px 的内嵌 PNG 支持不齐，BMP 是所有 Windows 版本都认的格式。
    """
    stride = size * 4 + 1  # render() 每行首字节是 PNG filter 标记
    pixels = bytearray()
    for y in range(size - 1, -1, -1):  # DIB 行序自下而上
        row = raw[y * stride + 1:(y + 1) * stride]
        for x in range(size):
            r, g, b, a = row[x * 4:x * 4 + 4]
            pixels += bytes((b, g, r, a))  # BGRA
    # biHeight 为实际高度两倍：XOR（像素）+ AND（透明掩码）两部分
    header = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, len(pixels), 0, 0, 0, 0)
    mask_stride = ((size + 31) // 32) * 4  # 1bpp，按 32 位对齐；alpha 已够用，掩码全 0
    return header + bytes(pixels) + bytes(mask_stride * size)


def write_ico(path: str, sizes=ICO_SIZES) -> None:
    """写出多尺寸 ICO：每个尺寸独立矢量渲染，256 用 PNG 内嵌，其余用 BMP。"""
    images = []
    for size in sizes:
        raw = render(size)
        data = png_bytes(size, raw) if size >= 256 else bmp_image(size, raw)
        images.append((size, data))

    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = bytearray()
    blob = bytearray()
    for size, data in images:
        dim = 0 if size >= 256 else size  # 0 表示 256
        entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
        blob += data

    with open(path, "wb") as f:
        f.write(header)
        f.write(bytes(entries))
        f.write(bytes(blob))


def make_icns(png_path: str, icns_path: str) -> bool:
    """生成 macOS icns（16~1024 全档）。

    ≤47pt 的小档按紧凑版式矢量重绘：直接缩放 1024 会让留白吃掉一半画幅，
    16/32pt 下的人字细成一团灰——这正是「图标看着糊」的主因。
    大档用 sips 重采样，从 1024 缩到 128pt 以上足够锐利，
    而纯 Python 逐像素重绘大图耗时不成比例。
    """
    if not (shutil.which("sips") and shutil.which("iconutil")):
        print("[icon] 未找到 sips/iconutil，跳过 icns 生成（仅 macOS 可用）")
        return False

    # (像素边长, 逻辑 pt, iconset 文件名)
    specs = [
        (16, 16, "icon_16x16.png"), (32, 16, "icon_16x16@2x.png"),
        (32, 32, "icon_32x32.png"), (64, 32, "icon_32x32@2x.png"),
        (128, 128, "icon_128x128.png"), (256, 128, "icon_128x128@2x.png"),
        (256, 256, "icon_256x256.png"), (512, 256, "icon_256x256@2x.png"),
        (512, 512, "icon_512x512.png"), (1024, 512, "icon_512x512@2x.png"),
    ]
    tmp = tempfile.mkdtemp(prefix="fm-iconset-")
    iconset = os.path.join(tmp, "icon.iconset")
    os.makedirs(iconset, exist_ok=True)
    try:
        for px, pt, name in specs:
            out = os.path.join(iconset, name)
            if pt <= SMALL_SIZE_LIMIT:
                write_png(out, px, render(px, small=True))
            else:
                subprocess.run(
                    ["sips", "-z", str(px), str(px), png_path, "--out", out],
                    check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )
        subprocess.run(
            ["iconutil", "-c", "icns", iconset, "-o", icns_path],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        return True
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def write_favicon_svg(path: str) -> None:
    """输出浏览器 favicon（矢量）。

    与 PNG 图标同一套几何参数（渐变、圆角比例、FM 笔画位置与粗细），
    唯一区别是满版不留意白——浏览器标签页本身很小，留白会让图形缩得看不清。
    """
    view = 64.0
    center = view / 2.0
    radius = CORNER_RATIO * view
    stroke = STROKE_RATIO * view
    stops = "\n".join(
        '      <stop offset="{:.2f}" stop-color="#{:02X}{:02X}{:02X}"/>'.format(off, *rgb)
        for off, rgb in STOPS
    )
    paths = []
    for (ax, ay), (bx, by) in glyph_points(view):
        paths.append(
            '  <path d="M{:.2f} {:.2f} L{:.2f} {:.2f}" stroke="#FFFFFF" '
            'stroke-width="{:.2f}" stroke-linecap="round"/>'.format(
                center + ax, center + ay, center + bx, center + by, stroke * 2
            )
        )
    svg = f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {view:g} {view:g}" fill="none">
  <!-- 由 tools/gen_icon.py 生成，与打包图标同源，请勿手改 -->
  <defs>
    <linearGradient id="zj-g" x1="0" y1="0" x2="{view:g}" y2="{view:g}" gradientUnits="userSpaceOnUse">
{stops}
    </linearGradient>
  </defs>
  <rect width="{view:g}" height="{view:g}" rx="{radius:.2f}" fill="url(#zj-g)"/>
{chr(10).join(paths)}
</svg>
"""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(svg)


def main() -> None:
    os.makedirs(ICONS, exist_ok=True)
    t0 = time.time()
    render_t0 = t0

    raw = render(SIZE)
    write_png(ICON_PNG, SIZE, raw)
    print(f"[icon] {ICON_PNG} ({SIZE}x{SIZE}) 用时 {time.time() - render_t0:.1f}s")

    render_t0 = time.time()
    for size in PNG_SIZES:
        name = f"{size}x{size}.png" if size != 256 else "128x128@2x.png"
        write_png(os.path.join(ICONS, name), size, render(size))
    print(f"[icon] {', '.join(str(s) for s in PNG_SIZES)} 档 用时 {time.time() - render_t0:.1f}s")

    render_t0 = time.time()
    write_ico(ICON_ICO)
    print(f"[icon] {ICON_ICO} ({'/'.join(str(s) for s in ICO_SIZES)}) 用时 {time.time() - render_t0:.1f}s")

    render_t0 = time.time()
    for size in TILE_SIZES:
        write_png(os.path.join(ICONS, f"Square{size}x{size}Logo.png"), size, render(size, tile=True))
    print(f"[icon] Windows 磁贴 {len(TILE_SIZES)} 档 用时 {time.time() - render_t0:.1f}s")

    if make_icns(ICON_PNG, ICON_ICNS):
        print(f"[icon] {ICON_ICNS}")

    write_favicon_svg(FAVICON_SVG)
    print(f"[icon] {FAVICON_SVG}")
    print(f"[icon] 合计 {time.time() - t0:.1f}s")


if __name__ == "__main__":
    main()
