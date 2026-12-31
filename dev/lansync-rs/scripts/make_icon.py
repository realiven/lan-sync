"""把 LanSync 图标底色改成与 ITM 工作台一致的橙红渐变。

构图沿用 assets/lansync.png 现有形状：圆角方块 + 白色双层文件夹（后层半透明白），
只替换底色：
    原底色 #2f6fe4 纯色  →  TOP(252,120,83) → BOTTOM(227,65,31) 垂直渐变
白色文件夹、半透明白色后层、圆角外透明和抗锯齿边缘都按原图保留。

当前底色从图标中心列上下两段背景像素拟合，所以蓝底、橙底都能运行：
已经换成目标渐变后再运行一次，结果不变。

产出：
    assets/lansync.png   1024×1024  网页 logo、窗口图标
    assets/lansync.ico   16/20/24/32/40/48/64/96/128/256  favicon、托盘、快捷方式

用法：python scripts/make_icon.py
"""

from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"

# 与 dev-itm-workben/scripts/make_icon.py 完全一致的底色渐变（橙红）
TOP = (252, 120, 83)
BOTTOM = (227, 65, 31)
WHITE = (255, 255, 255)
SIZES = [(16, 16), (20, 20), (24, 24), (32, 32), (40, 40), (48, 48), (64, 64), (96, 96), (128, 128), (256, 256)]


def target_bg(y: int, n: int) -> tuple:
    """第 y 行的目标底色（与 ITM 图标同一公式）。"""
    t = y / max(n - 1, 1)
    return tuple(round(TOP[i] + (BOTTOM[i] - TOP[i]) * t) for i in range(3))


def fit_bg(px, w: int, h: int):
    """从中心列上下两段背景像素拟合当前底色的垂直渐变（纯色底拟合为常数）。"""
    x = w // 2

    def avg(center: int) -> tuple:
        rows = [px[x, y][:3] for y in range(center - 20, center + 21) if px[x, y][3] == 255]
        return tuple(sum(c[i] for c in rows) / len(rows) for i in range(3))

    y0, y1 = round(h * 0.08), round(h * 0.88)
    c0, c1 = avg(y0), avg(y1)

    def bg(y: int) -> tuple:
        t = (y - y0) / (y1 - y0)
        return tuple(c0[i] + (c1[i] - c0[i]) * t for i in range(3))

    return bg


def is_target(px, w: int, h: int) -> bool:
    """抽查中心列上下两段背景像素，是否已经是目标橙红渐变。"""
    x = w // 2
    ys = list(range(round(h * 0.06), round(h * 0.10) + 1, 5))
    ys += list(range(round(h * 0.86), round(h * 0.92) + 1, 5))
    return all(px[x, y][3] == 255 and px[x, y][:3] == target_bg(y, h) for y in ys)


def recolor(src: Image.Image) -> Image.Image:
    """把底色换成橙红渐变，白色文件夹与透明边缘按原图保留。"""
    w, h = src.size
    px = src.load()
    # 已经是目标渐变：原样返回，重复运行逐字节不变
    # （边缘像素经投影+取整来回一次会有 ±1 漂移，所以不做二次换算）
    if is_target(px, w, h):
        return src.copy()
    bg = fit_bg(px, w, h)
    out = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    op = out.load()
    for y in range(h):
        cur = bg(y)
        tgt = target_bg(y, h)
        v = [WHITE[i] - cur[i] for i in range(3)]
        denom = sum(c * c for c in v)
        for x in range(w):
            r, g, b, a = px[x, y]
            if a == 0:
                continue
            # 白色覆盖度：原像素在「当前底色 → 白」连线上的投影
            cov = ((r - cur[0]) * v[0] + (g - cur[1]) * v[1] + (b - cur[2]) * v[2]) / denom
            # 背景/白色像素直接归位，避免拟合误差带来 ±1 的漂移
            cov = 0.0 if cov < 0.02 else 1.0 if cov > 0.98 else cov
            op[x, y] = tuple(round(tgt[i] + (WHITE[i] - tgt[i]) * cov) for i in range(3)) + (a,)
    return out


def main() -> None:
    png = ASSETS / "lansync.png"
    ico = ASSETS / "lansync.ico"
    src = Image.open(png).convert("RGBA")
    icon = recolor(src)
    icon.save(png)
    icon.save(ico, format="ICO", sizes=SIZES)
    print(f"已写入 {png.relative_to(ROOT)}（{icon.width}×{icon.height}）")
    print(f"已写入 {ico.relative_to(ROOT)}（{len(SIZES)} 个尺寸：{'/'.join(str(s[0]) for s in SIZES)}）")


if __name__ == "__main__":
    main()
