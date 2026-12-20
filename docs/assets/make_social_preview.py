"""Generate docs/assets/social-preview.png (1280x620) from dashboard.png.

Run from anywhere:  python docs/assets/make_social_preview.py
Requires Pillow. The output is uploaded once via the repository
Settings -> General -> Social preview UI (GitHub has no API for it).
"""

from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

HERE = Path(__file__).resolve().parent
BG = (13, 17, 23)
FG = (201, 209, 217)
ACCENT = (88, 166, 255)


def font(candidates, size):
    for c in candidates:
        try:
            return ImageFont.truetype(c, size)
        except OSError:
            continue
    return ImageFont.load_default()


def main() -> None:
    canvas = Image.new("RGB", (1280, 620), BG)
    d = ImageDraw.Draw(canvas)
    title_f = font(
        [r"C:\Windows\Fonts\seguisb.ttf", r"C:\Windows\Fonts\segoeuib.ttf",
         "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"], 64)
    sub_f = font(
        [r"C:\Windows\Fonts\segoeui.ttf",
         "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"], 26)

    d.text((64, 40), "Prloom", font=title_f, fill=(255, 255, 255))
    title_w = d.textbbox((0, 0), "Prloom", font=title_f)[2]
    d.text((64 + title_w + 28, 74), "Rust TUI for GitHub PRs", font=sub_f, fill=ACCENT)
    d.text(
        (64, 124),
        "Dispatch your own AI agent in isolated worktrees — with budgets, dedup, and settlement gates.",
        font=sub_f, fill=FG)

    shot = Image.open(HERE / "dashboard.png").convert("RGBA")
    target_h = 420
    target_w = round(shot.width * target_h / shot.height)
    shot = shot.resize((target_w, target_h), Image.LANCZOS)
    x = (1280 - target_w) // 2
    canvas.paste(shot, (x, 620 - target_h - 16), shot)

    out = HERE / "social-preview.png"
    canvas.save(out)
    print(f"wrote {out} ({canvas.width}x{canvas.height})")


if __name__ == "__main__":
    main()
