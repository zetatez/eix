#!/usr/bin/env python3
"""Render the eix demo frames, cover, captions and manifest.

Route: PIL mock, not live capture. Every label, glyph and colour below was read
out of the product source (see frames/NOTES.md); nothing is invented. Live
capture was rejected because each scene needs a different daemon state (task
board mid-dispatch, a pending approval card, a held write lock) that cannot be
produced deterministically offline.
"""

from __future__ import annotations

import pathlib
import textwrap

from PIL import Image, ImageDraw, ImageFont

ROOT = pathlib.Path(__file__).resolve().parents[3]
OUT = ROOT / "assets" / "demo-video" / "frames"
OUT.mkdir(parents=True, exist_ok=True)

CJK_BOLD = "/usr/share/fonts/adobe-source-han-sans/SourceHanSansCN-Bold.otf"
CJK_REG = "/usr/share/fonts/adobe-source-han-sans/SourceHanSansCN-Regular.otf"
MONO = "/usr/share/fonts/adobe-source-code-pro/SourceCodePro-Regular.otf"

# `dark-eix` from crates/eix-core/src/config/theme_data.rs
BG = "#171b1c"
PANEL = "#202627"
NORMAL = "#d8dad8"
COMMENT = "#99a09e"
STRING = "#80b979"
FUNC = "#1e66f5"
ERR = "#ec5f66"
ACCENT = "#ffc799"

W, H = 1920, 1080
CAPTION_H = 140
REPO = "github.com/zetatez/eix"


def font(path: str, size: int) -> ImageFont.FreeTypeFont:
    return ImageFont.truetype(path, size)


F_TITLE = font(CJK_BOLD, 96)
F_SUB = font(CJK_REG, 40)
F_H1 = font(CJK_BOLD, 52)
F_BODY = font(CJK_REG, 32)
F_SMALL = font(CJK_REG, 26)
F_MONO = font(MONO, 26)
F_MONO_SM = font(MONO, 22)
F_CAP = font(CJK_REG, 40)


def new_canvas() -> Image.Image:
    return Image.new("RGB", (W, H), BG)


def panel(draw: ImageDraw.ImageDraw, box, fill=PANEL, outline=None, width=2):
    draw.rounded_rectangle(box, radius=10, fill=fill, outline=outline, width=width)


def text(draw, xy, s, f, fill=NORMAL, anchor="la"):
    draw.text(xy, s, font=f, fill=fill, anchor=anchor)


def wrap_cjk(s: str, limit: int) -> list[str]:
    """Wrap at `limit` characters, never mid-line beyond it."""
    out, line = [], ""
    for ch in s:
        if len(line) >= limit:
            out.append(line)
            line = ""
        line += ch
    if line:
        out.append(line)
    return out


def caption(draw: ImageDraw.ImageDraw, text_lines: list[str]):
    """Draw the caption band so the video reads without soft subs."""
    top = H - CAPTION_H
    draw.rectangle([0, top, W, H], fill="#0e1112")
    draw.line([0, top, W, top], fill="#2a3234", width=2)
    y = top + 30
    for line in text_lines[:2]:
        text(draw, (W // 2, y), line, F_CAP, NORMAL, anchor="ma")
        y += 52


def terminal_frame(draw, box, tabs: list[str], active: int = 0):
    """A pane frame with a tab strip, the shape the TUI draws."""
    x0, y0, x1, y1 = box
    panel(draw, box, fill="#111516", outline="#2a3234")
    tw = (x1 - x0) // max(1, len(tabs))
    for i, name in enumerate(tabs):
        tx = x0 + i * tw
        fill = PANEL if i == active else "#151a1b"
        draw.rectangle([tx + 2, y0 + 2, tx + tw - 2, y0 + 44], fill=fill)
        text(
            draw,
            (tx + 16, y0 + 14),
            name,
            F_MONO_SM,
            ACCENT if i == active else COMMENT,
        )
    return (x0 + 18, y0 + 60, x1 - 18, y1 - 18)


def scene_1_title() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 360), "eix", font(CJK_BOLD, 220), NORMAL, anchor="mm")
    text(d, (W // 2, 520), "终端里的 AI 编码代理", F_SUB, STRING, anchor="ma")
    d.line([560, 590, 1360, 590], fill="#2a3234", width=2)
    text(d, (W // 2, 640), "协调者 + worker 并行", F_H1, ACCENT, anchor="ma")
    text(d, (W // 2, 760), "字幕随讲解同步显示", F_SMALL, COMMENT, anchor="ma")
    lines = ["eix：终端里的 AI 编码代理", "协调者 + worker，并行干活"]
    caption(d, lines)
    img.save(OUT / "01-title.png")
    return lines


def scene_2_problem() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 90), "问题：一次只能跑一件事", F_H1, ERR, anchor="ma")
    body = terminal_frame(
        d, (140, 180, 1780, 640), ["1 □ 单会话", "2 ⠼ 等待中"], active=0
    )
    y = body[1] + 10
    rows = [
        ("> 重构认证模块", STRING),
        ("", NORMAL),
        ("◇  read_file src/auth.rs", COMMENT),
        ("   ● ok  1.2s", STRING),
        ("◇  apply_patch src/auth.rs", COMMENT),
        ("   ● ok  0.4s", STRING),
        ("◇  exec_command cargo test", COMMENT),
        ("   ◐ running  4m12s …", ACCENT),
        ("", NORMAL),
        ("后面的任务只能排队。你在等。", ERR),
    ]
    for s, color in rows:
        text(d, (body[0], y), s, F_MONO, color)
        y += 38
    lines = ["一个终端，一个 agent", "任务只能串行，你只能等"]
    caption(d, lines)
    img.save(OUT / "02-problem.png")
    return lines


def scene_3_core() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(
        d, (W // 2, 80), "核心思路：协调者派发，worker 并行", F_H1, STRING, anchor="ma"
    )
    # coordinator strip, the shape crates/eix-tui/src/tui/widgets/blocks.rs draws
    strip = (140, 170, 1780, 300)
    panel(d, strip, fill=PANEL, outline="#2a3234")
    tiles = [
        ("5e76be38  worker-a", "~1 +1", ACCENT),
        ("090cc8c8  worker-b", "~1", ACCENT),
        ("a41d9f02  worker-c", "idle", COMMENT),
    ]
    tw = (1780 - 140) // 3
    for i, (name, load, color) in enumerate(tiles):
        tx = 140 + i * tw + 12
        panel(d, (tx, 182, tx + tw - 24, 288), fill="#151a1b", outline="#2a3234")
        text(d, (tx + 14, 194), name, F_MONO_SM, NORMAL)
        text(d, (tx + 14, 234), load, F_MONO, color)
        text(d, (tx + 14, 262), "spawn_task dispatched", F_MONO_SM, COMMENT)
    # board rows, marks come from task_picker_items()
    board = (140, 330, 1780, 800)
    panel(d, board, fill="#111516", outline="#2a3234")
    text(d, (162, 344), "任务板 · task board", F_BODY, NORMAL)
    rows = [
        ("[~]", "重构 auth 模块", "running · mode full (inherited) · 5e76be38"),
        ("[~]", "补 migration 测试", "running · mode full (inherited) · 090cc8c8"),
        ("[ ]", "更新 README 示例", "queued · mode full (inherited)"),
        ("[x]", "拆分 session 模块", "done · 210 file(s) · 12154b3c"),
    ]
    y = 400
    for mark, title, detail in rows:
        color = ACCENT if mark == "[~]" else (COMMENT if mark == "[ ]" else STRING)
        text(d, (170, y), mark, F_MONO, color)
        text(d, (250, y), title, F_BODY, NORMAL)
        text(d, (250, y + 36), detail, F_MONO_SM, COMMENT)
        y += 92
    lines = ["协调者把任务派给 worker", "任务板显示排队、运行、完成"]
    caption(d, lines)
    img.save(OUT / "03-core.png")
    return lines


def scene_4_dispatch() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(
        d,
        (W // 2, 70),
        "派发任务：两个 worker 同时写不同的文件",
        F_H1,
        STRING,
        anchor="ma",
    )
    left = terminal_frame(d, (110, 150, 960, 820), ["1 □ 协调者"], 0)
    y = left[1]
    for s, c in [
        ("> 把这两件事并行推进", STRING),
        ("", NORMAL),
        ('◇  spawn_task "重构 auth"', COMMENT),
        ("   write_set src/auth.rs", COMMENT),
        ("   ● ok  task 2f9cb967", STRING),
        ('◇  spawn_task "补测试"', COMMENT),
        ("   write_set tests/auth.rs", COMMENT),
        ("   ● ok  task ecf1b1d3", STRING),
        ("", NORMAL),
        ("▸ 两个任务运行中", ACCENT),
    ]:
        text(d, (left[0], y), s, F_MONO, c)
        y += 34
    right = terminal_frame(
        d, (990, 150, 1820, 820), ["2 □ worker-a", "3 ⠼ worker-b"], 0
    )
    y = right[1]
    for s, c in [
        ("◇  write_file src/auth.rs", COMMENT),
        ("   ● locked by 2f9cb967", ACCENT),
        ("   ● ok  0.3s", STRING),
        ("", NORMAL),
        ("◇  exec_command cargo test", COMMENT),
        ("   ◐ running 12s", ACCENT),
        ("", NORMAL),
        ("leased: src/auth.rs", COMMENT),
        ("leased: tests/auth.rs", COMMENT),
        ("", NORMAL),
        ("同一文件只有一个持有者", STRING),
    ]:
        text(d, (right[0], y), s, F_MONO, c)
        y += 34
    lines = ["一次派两个任务，各写各的文件", "写锁保证同一文件只有一个人写"]
    caption(d, lines)
    img.save(OUT / "04-dispatch.png")
    return lines


def scene_5_approval() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 70), "审批：full 权限也可以先问一句", F_H1, ACCENT, anchor="ma")
    cfg = (110, 150, 900, 430)
    panel(d, cfg, fill="#111516", outline="#2a3234")
    text(d, (136, 166), "config.toml", F_MONO_SM, COMMENT)
    for i, s in enumerate(
        ["[tools]", 'approval = "ask"', 'sandbox = "auto"', "", "session mode = full"]
    ):
        text(d, (136, 206 + i * 40), s, F_MONO, STRING if "approval" in s else NORMAL)
    card = (940, 150, 1820, 700)
    panel(d, card, fill=PANEL, outline=ERR, width=3)
    text(d, (966, 168), "⚠ 审批请求 · worker-a", F_BODY, ERR)
    rows = [
        ("tool", "exec_command"),
        ("cmd", "cargo publish --dry-run"),
        ("risk", "medium · network"),
        ("why", "approval policy is `ask`; full mode would allow this request"),
    ]
    y = 230
    for k, v in rows:
        text(d, (966, y), k, F_MONO_SM, COMMENT)
        text(d, (1060, y), v, F_MONO, NORMAL)
        y += 52
    text(d, (966, 560), "[ allow once ]   [ deny ]", F_MONO, STRING)
    text(d, (940, 730), "在 worker 或协调者里回答，卡片两处同时消失", F_SMALL, COMMENT)
    lines = ["full 权限 + approval = ask", "每条命令先问，答一次就放行"]
    caption(d, lines)
    img.save(OUT / "05-approval.png")
    return lines


def scene_6_git() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 70), "git changes：不离开终端也能看提交", F_H1, FUNC, anchor="ma")
    left = (110, 150, 780, 820)
    panel(d, left, fill="#111516", outline="#2a3234")
    text(d, (134, 166), "1 files  2 branches  3 commits", F_MONO_SM, COMMENT)
    rows = [
        ("M  src/tui/app/mod.rs", STRING),
        ("   src/tui/view.rs", NORMAL),
        ("A  assets/demo-video/", STRING),
        ("", NORMAL),
        ("2 branches", COMMENT),
        ("", NORMAL),
        ("3 commits", COMMENT),
        ("52a1c0e  workers chunk", NORMAL),
        ("b03f7d1  git pane", NORMAL),
    ]
    y = 210
    for s, c in rows:
        text(d, (134, y), s, F_MONO, c)
        y += 40
    right = (800, 150, 1820, 820)
    panel(d, right, fill="#111516", outline="#2a3234")
    text(d, (824, 166), " commit · 52a1c0e ", F_MONO, ACCENT)
    diff = [
        ("  j/k scroll · PgUp/PgDn page · g/G first/last · Esc back", COMMENT),
        ("", NORMAL),
        ("+fn worker_tiles(", STRING),
        ("+    let running = queued.len();", STRING),
        ("-    let running = 0;", ERR),
        ("+    draw_tiles(frame, running);", STRING),
        ("", NORMAL),
        ("Space/s stage · u unstage · Esc back", COMMENT),
    ]
    y = 214
    for s, c in diff:
        text(d, (824, y), s, F_MONO, c)
        y += 40
    lines = ["space 暂存 · Enter 看提交", "提交内容显示在右侧面板"]
    caption(d, lines)
    img.save(OUT / "06-git.png")
    return lines


def scene_7_showcase() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 70), "28 套配色，8 套有明暗两版", F_H1, STRING, anchor="ma")
    names = [
        "light-eix        dark-eix",
        "light-ayu        dark-ayu",
        "light-github     dark-github",
        "light-gruvbox    dark-gruvbox",
        "light-solarized  dark-solarized",
        "light-everforest dark-everforest",
        "light-modus      dark-modus",
        "light-ocean      dark-ocean",
        "dark-dracula        （独立）",
        "light-peachpuff     （独立）",
    ]
    y = 180
    for i, s in enumerate(names):
        text(d, (150, y), s, F_MONO, ERR if "✗" in s else (ACCENT if i < 2 else NORMAL))
        y += 44
    picker = (980, 170, 1820, 620)
    panel(d, picker, fill=PANEL, outline="#2a3234")
    text(d, (1004, 186), "coordinators — search a project", F_MONO, ACCENT)
    for i, s in enumerate(
        [
            "eix          coordinator  3 workers",
            "obsidian     coordinator  1 worker",
            "buckets      no coordinator yet",
        ]
    ):
        text(d, (1004, 240 + i * 46), s, F_MONO, NORMAL if i else STRING)
    text(d, (980, 650), "leader + p 列出所有项目协调者", F_SMALL, COMMENT)
    text(d, (980, 720), "会话名每 5 轮按工作内容重命名", F_SMALL, COMMENT)
    lines = ["28 套配色，leader+p 切换项目", "会话名随工作进展自动更新"]
    caption(d, lines)
    img.save(OUT / "07-showcase.png")
    return lines


def scene_8_reliability() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 70), "可靠性：坏掉了也不会悄悄出错", F_H1, ACCENT, anchor="ma")
    blocks = [
        (
            "重启恢复",
            [
                "task running → daemon died",
                "→ re-queued at startup",
                "→ resumes 1/1 · note on board",
            ],
            STRING,
        ),
        (
            "补丁宁缺勿错",
            [
                "hunk does not match",
                "→ refused, not misapplied",
                "→ names the nearest lines",
            ],
            STRING,
        ),
        (
            "写锁带 TTL",
            ["owner died mid-write", "→ lease expires", "→ next task proceeds"],
            STRING,
        ),
    ]
    x = 110
    for title, rows, color in blocks:
        panel(d, (x, 180, x + 540, 700), fill="#111516", outline="#2a3234")
        text(d, (x + 26, 200), title, F_BODY, color)
        y = 262
        for s in rows:
            text(d, (x + 26, y), s, F_MONO_SM, NORMAL)
            y += 34
        x += 570
    lines = ["重启后自动续跑中断的任务", "补丁对不上就拒绝；写锁有 TTL"]
    caption(d, lines)
    img.save(OUT / "08-reliability.png")
    return lines


def scene_9_start() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 70), "上手三步", F_H1, STRING, anchor="ma")
    rows = [
        ("1", "git clone git@github.com:zetatez/eix.git", "cargo build --offline"),
        (
            "2",
            "cp config.tmpl.toml ~/.config/eix/config.toml",
            "每一项都有注释和默认值",
        ),
        ("3", '[tools] approval = "ask"', "full 权限，命令仍然先问"),
    ]
    y = 210
    for n, cmd, note in rows:
        panel(d, (140, y, 1780, y + 190), fill="#111516", outline="#2a3234")
        text(d, (180, y + 30), n, F_H1, ACCENT)
        text(d, (270, y + 30), cmd, F_MONO, STRING)
        text(d, (270, y + 100), note, F_BODY, COMMENT)
        y += 220
    lines = ["源码编译，模板配置起步", "approval = ask 是推荐起点"]
    caption(d, lines)
    img.save(OUT / "09-start.png")
    return lines


def scene_10_end() -> list[str]:
    img = new_canvas()
    d = ImageDraw.Draw(img)
    text(d, (W // 2, 300), "eix", font(CJK_BOLD, 200), NORMAL, anchor="mm")
    text(d, (W // 2, 450), REPO, font(MONO, 40), STRING, anchor="ma")
    d.line([620, 520, 1300, 520], fill="#2a3234", width=2)
    text(d, (W // 2, 570), "字幕由 eix 生成", F_SUB, COMMENT, anchor="ma")
    text(d, (W // 2, 680), "点个关注，不迷路", F_H1, ACCENT, anchor="ma")
    lines = ["github.com/zetatez/eix", "字幕由 eix 生成 · 欢迎关注"]
    caption(d, lines)
    img.save(OUT / "10-end.png")
    return lines


SCENES = [
    ("01-title.png", 0, 15, scene_1_title),
    ("02-problem.png", 15, 35, scene_2_problem),
    ("03-core.png", 50, 45, scene_3_core),
    ("04-dispatch.png", 95, 45, scene_4_dispatch),
    ("05-approval.png", 140, 45, scene_5_approval),
    ("06-git.png", 185, 45, scene_6_git),
    ("07-showcase.png", 230, 40, scene_7_showcase),
    ("08-reliability.png", 270, 40, scene_8_reliability),
    ("09-start.png", 310, 30, scene_9_start),
    ("10-end.png", 340, 20, scene_10_end),
]


def srt_time(seconds: float) -> str:
    h, rem = divmod(int(seconds), 3600)
    m, s = divmod(rem, 60)
    ms = int(round((seconds - int(seconds)) * 1000))
    return f"{h:02d}:{m:02d}:{s:02d},{ms:03d}"


def write_captions(captions: list[list[str]]):
    out = []
    for i, ((_, start, dur, _), lines) in enumerate(zip(SCENES, captions), 1):
        out.append(str(i))
        out.append(f"{srt_time(start)} --> {srt_time(start + dur)}")
        out.extend(lines)
        out.append("")
    (OUT / "captions.srt").write_text("\n".join(out), encoding="utf-8")


def write_manifest():
    rows = [f"{name}\t{start}\t{dur}" for name, start, dur, _ in SCENES]
    (OUT / "manifest.txt").write_text("\n".join(rows) + "\n", encoding="utf-8")


def cover():
    w, h = 1146, 717
    img = Image.new("RGB", (w, h), BG)
    d = ImageDraw.Draw(img)
    for i in range(h):
        shade = int(23 + (i / h) * 10)
        d.line([0, i, w, i], fill=(shade, shade + 4, shade + 5))
    text(d, (60, 150), "eix", font(CJK_BOLD, 150), NORMAL)
    text(d, (66, 330), "终端里的 AI 编码代理", font(CJK_BOLD, 44), STRING)
    text(d, (66, 410), "协调者 + worker · 并行写代码", font(CJK_REG, 34), ACCENT)
    text(d, (66, 470), "写锁 · 审批 · 重启续跑", font(CJK_REG, 30), COMMENT)
    text(d, (66, 620), REPO, font(MONO, 26), COMMENT)
    img.save(OUT / "cover.png")


def main():
    captions = [fn() for _, _, _, fn in SCENES]
    write_captions(captions)
    write_manifest()
    cover()
    print(f"frames={len(SCENES)} seconds={sum(s[2] for s in SCENES)}")


if __name__ == "__main__":
    main()
