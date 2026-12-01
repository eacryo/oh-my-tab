#!/usr/bin/env python3
# Burn the fixed v6 key-bindings captions into a recording. The ffmpeg build on this machine does
# not include libass/drawtext, so the captions are rendered as transparent PNG segments and overlaid
# once as a variable-duration video track.
from PIL import Image, ImageDraw, ImageFilter, ImageFont
from pathlib import Path
import json
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
src = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / 'docs/videos/promo/out/v6-keybindings-175356.mov'
out = Path(sys.argv[2]) if len(sys.argv) > 2 else ROOT / 'docs/videos/promo/out/v6-keybindings-175356-subtitled.mp4'

probe = json.loads(subprocess.check_output([
    'ffprobe', '-v', 'error',
    '-show_entries', 'stream=width,height:format=duration',
    '-of', 'json', str(src),
], text=True))
video_stream = next(s for s in probe['streams'] if 'width' in s)
w, h = int(video_stream['width']), int(video_stream['height'])
duration = float(probe['format']['duration'])

body_size = round(h * 0.0282)
key_size = round(h * 0.0262)
body_font = ImageFont.truetype('/System/Library/Fonts/Hiragino Sans GB.ttc', body_size, index=2)
key_font = ImageFont.truetype('/System/Library/Fonts/SFNS.ttf', key_size)

# key=None means a plain centered caption. Keeping the key separate lets the renderer draw it as a
# small macOS-like keycap instead of burying it in one flat line of text.
captions = [
    (0.15, 1.60, None, '窗口吸附会随当前状态流转'),
    (1.60, 3.40, '⌥↑', '普通窗口 → 最大化'),
    (3.40, 5.30, '⌥↓', '最大化 → 下半屏'),
    (5.30, 7.20, '⌥↑', '下半屏 → 上半屏'),
    (7.20, 9.00, '⌥←', '上半屏 → 左半屏'),
    (9.00, 11.00, '⌥→', '左半屏 → 右半屏'),
    (11.00, 13.40, '⌥I', '打开系统设置'),
    (13.40, 17.00, '⌥E', '新建最大化 Finder 窗口'),
    (17.00, 20.20, '⌥D', '显示桌面'),
    (20.20, 23.10, '⌥D', '再次按下，恢复窗口'),
    (23.10, 27.20, 'Control', '双击，定位鼠标指针'),
]

def text_bbox(draw, text, font):
    return draw.textbbox((0, 0), text, font=font)


def text_wh(draw, text, font):
    bbox = text_bbox(draw, text, font)
    return bbox[2] - bbox[0], bbox[3] - bbox[1]


def rounded_gradient(size, radius, top, bottom):
    width, height = size
    gradient = Image.new('RGBA', (1, height))
    for y in range(height):
        t = y / max(height - 1, 1)
        color = tuple(round(top[i] + (bottom[i] - top[i]) * t) for i in range(4))
        gradient.putpixel((0, y), color)
    gradient = gradient.resize(size)
    mask = Image.new('L', size, 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, width - 1, height - 1), radius=radius, fill=255)
    result = Image.new('RGBA', size, (0, 0, 0, 0))
    result.paste(gradient, (0, 0), mask)
    return result


def draw_body_text(draw, xy, text):
    # Render the transition arrow as an accent while keeping the rest white. Splitting is enough
    # here because captions never contain more than one transition arrow.
    x, y = xy
    if '→' not in text:
        draw.text((x, y), text, font=body_font, fill=(255, 255, 255, 245))
        return
    before, after = text.split('→', 1)
    draw.text((x, y), before, font=body_font, fill=(255, 255, 255, 245))
    before_w, _ = text_wh(draw, before, body_font)
    draw.text((x + before_w, y), '→', font=body_font, fill=(105, 178, 255, 255))
    arrow_w, _ = text_wh(draw, '→', body_font)
    draw.text((x + before_w + arrow_w, y), after, font=body_font, fill=(255, 255, 255, 245))


def render(key, body, path):
    im = Image.new('RGBA', (w, h), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)

    pad_x = round(body_size * 0.54)
    pad_y = round(body_size * 0.28)
    gap = round(body_size * 0.30)
    body_w, body_h = text_wh(d, body, body_font)

    cap_im = None
    cap_w = cap_h = 0
    if key is not None:
        key_w, key_h = text_wh(d, key, key_font)
        cap_w = key_w + round(key_size * 0.72)
        cap_h = round(key_size * 1.38)
        cap_im = rounded_gradient(
            (cap_w, cap_h),
            round(key_size * 0.30),
            (255, 255, 255, 248),
            (218, 224, 232, 248),
        )
        cap_draw = ImageDraw.Draw(cap_im)
        cap_draw.rounded_rectangle(
            (0, 0, cap_w - 1, cap_h - 1),
            radius=round(key_size * 0.30),
            outline=(35, 45, 60, 55),
            width=2,
        )
        key_bbox = text_bbox(cap_draw, key, key_font)
        key_x = (cap_w - (key_bbox[2] - key_bbox[0])) / 2 - key_bbox[0]
        key_y = (cap_h - (key_bbox[3] - key_bbox[1])) / 2 - key_bbox[1] - 1
        cap_draw.text((key_x, key_y), key, font=key_font, fill=(25, 31, 40, 255))

    content_w = body_w + (cap_w + gap if cap_im is not None else 0)
    content_h = max(body_h, cap_h)
    box_w = content_w + pad_x * 2
    box_h = content_h + pad_y * 2
    x0 = round((w - box_w) / 2)
    y0 = h - round(h * 0.066) - box_h
    radius = round(box_h / 2)

    shadow = Image.new('RGBA', (w, h), (0, 0, 0, 0))
    shadow_draw = ImageDraw.Draw(shadow)
    shadow_draw.rounded_rectangle(
        (x0, y0 + round(body_size * 0.10), x0 + box_w, y0 + box_h + round(body_size * 0.10)),
        radius=radius,
        fill=(0, 0, 0, 105),
    )
    shadow = shadow.filter(ImageFilter.GaussianBlur(round(body_size * 0.16)))
    im.alpha_composite(shadow)

    d.rounded_rectangle((x0, y0, x0 + box_w, y0 + box_h), radius=radius, fill=(13, 17, 24, 184))
    d.rounded_rectangle((x0, y0, x0 + box_w, y0 + box_h), radius=radius, outline=(255, 255, 255, 32), width=2)

    content_x = x0 + pad_x
    body_bbox = text_bbox(d, body, body_font)
    body_x = content_x + (cap_w + gap if cap_im is not None else 0)
    body_y = y0 + (box_h - body_h) / 2 - body_bbox[1]
    if cap_im is not None:
        cap_y = y0 + round((box_h - cap_h) / 2)
        im.alpha_composite(cap_im, (content_x, cap_y))
    draw_body_text(d, (body_x, body_y), body)
    im.save(path)

with tempfile.TemporaryDirectory(prefix='omt-subtitles-') as td:
    td = Path(td)
    blank = td / 'blank.png'
    Image.new('RGBA', (w, h), (0, 0, 0, 0)).save(blank)
    entries = []
    cursor = 0.0
    for i, (start, end, key, body) in enumerate(captions):
        if start > cursor:
            entries.append((blank, start - cursor))
            cursor = start
        img = td / f'caption-{i}.png'
        render(key, body, img)
        entries.append((img, end - start))
        cursor = end
    if cursor < duration:
        entries.append((blank, duration - cursor))

    list_path = td / 'overlay.txt'
    with list_path.open('w') as f:
        for img, dur in entries:
            f.write(f"file '{img}'\n")
            f.write(f'duration {dur:.6f}\n')
        f.write(f"file '{entries[-1][0]}'\n")

    filtergraph = '[1:v]format=rgba,fps=60,setsar=1[cap];[0:v][cap]overlay=0:0:format=auto,format=yuv420p[out]'
    cmd = [
        'ffmpeg', '-hide_banner', '-y',
        '-i', str(src),
        '-f', 'concat', '-safe', '0', '-i', str(list_path),
        '-filter_complex', filtergraph,
        '-map', '[out]',
        '-t', f'{duration:.6f}',
        '-c:v', 'libx264', '-preset', 'veryfast', '-crf', '19',
        '-movflags', '+faststart',
        str(out),
    ]
    print('encoding', out)
    subprocess.run(cmd, check=True)
print(out)
