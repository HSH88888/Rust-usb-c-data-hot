#!/usr/bin/env python3
"""USB 인터넷 런처 아이콘 생성 (두 폰 + 케이블 + 신호).

    python3 tools/gen_icon.py
"""
import os

from PIL import Image, ImageDraw

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SIZES = {"mdpi": 48, "hdpi": 72, "xhdpi": 96, "xxhdpi": 144, "xxxhdpi": 192}

BG = (11, 15, 20, 255)
GREEN = (74, 222, 128, 255)
BLUE = (96, 165, 250, 255)
GREY = (143, 163, 176, 255)


def icon(size):
    s = size * 8
    img = Image.new("RGBA", (s, s), BG)
    d = ImageDraw.Draw(img)

    # 둥근 배경
    d.rounded_rectangle([s * 0.04, s * 0.04, s * 0.96, s * 0.96],
                        radius=s * 0.22, fill=(20, 28, 36, 255))

    # 왼쪽 폰(주는 쪽) — 초록
    d.rounded_rectangle([s * 0.13, s * 0.34, s * 0.35, s * 0.72],
                        radius=s * 0.05, fill=GREEN)
    # 오른쪽 폰(받는 쪽) — 파랑
    d.rounded_rectangle([s * 0.65, s * 0.34, s * 0.87, s * 0.72],
                        radius=s * 0.05, fill=BLUE)

    # USB-C 케이블
    d.rounded_rectangle([s * 0.35, s * 0.505, s * 0.65, s * 0.555],
                        radius=s * 0.025, fill=GREY)
    # 커넥터
    for cx in (0.335, 0.615):
        d.rounded_rectangle([s * cx, s * 0.475, s * (cx + 0.05), s * 0.585],
                            radius=s * 0.015, fill=(230, 240, 246, 255))

    # 신호 아크 (가운데 위)
    for i, r in enumerate((0.11, 0.17, 0.23)):
        box = [s * (0.5 - r), s * (0.44 - r * 1.9), s * (0.5 + r), s * (0.44 + r * 0.1)]
        d.arc(box, start=200, end=340, fill=GREEN if i == 0 else GREY,
              width=max(2, int(s * 0.018)))

    return img.resize((size, size), Image.LANCZOS)


def main():
    for name, px in SIZES.items():
        out = os.path.join(HERE, "app", "res", "mipmap-" + name, "ic_launcher.png")
        os.makedirs(os.path.dirname(out), exist_ok=True)
        icon(px).save(out)
        print(out, px)


if __name__ == "__main__":
    main()
