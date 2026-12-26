"""Export a clean distribution from Git HEAD. Never write into a live checkout."""
import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tomllib

import cairosvg
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parents[1]


def replace(path, changes):
    text = path.read_text()
    for before, after in changes.items():
        if before not in text:
            raise ValueError(f"Upstream changed {path}: missing {before!r}")
        text = text.replace(before, after)
    path.write_text(text)


def artwork(out, brand):
    logo = out / brand["logo"]
    icons = out / "apps/tauri/icons"
    shutil.copyfile(logo, icons / "icon.svg")
    shutil.copyfile(logo, out / "apps/tauri/splash/logo.svg")
    png = cairosvg.svg2png(url=str(logo), output_width=1024, output_height=1024)
    image = Image.open(io.BytesIO(png)).convert("RGBA")
    states = {"idle": brand["colors"]["primary"], "working": brand["colors"]["accent"],
              "error": "#ff4466", "disconnected": "#9299a5"}
    for path in [*icons.glob("*.png"), out / "web/public/logo.png", out / "web/dist/logo.png"]:
        with Image.open(path) as old:
            icon = image.resize(old.size, Image.Resampling.LANCZOS)
        if path.stem.startswith("tray-"):
            color = states[path.stem.removeprefix("tray-")]
            size = icon.width
            ImageDraw.Draw(icon).ellipse((size*0.55, size*0.55, size-1, size-1),
                                         fill=color, outline=brand["colors"]["background"])
        icon.save(path)
    image.save(icons / "icon.ico", sizes=[(n, n) for n in (16, 32, 48, 64, 128, 256)])
    image.save(icons / "icon.icns")
    image.resize((64, 64)).save(out / "docs/book/theme/favicon.png")
    shutil.copyfile(logo, out / "docs/book/theme/favicon.svg")
    for kind, width in [("banner", 1280), ("wordmark", 860)]:
        bg = brand["colors"]["background"]
        ink = brand["colors"]["primary"]
        svg = f'''<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="280">
<rect width="100%" height="100%" rx="28" fill="{bg}"/>
<g transform="translate({(width-800)//2},12)">
{logo.read_text()}
<text x="284" y="156" font-family="monospace" font-size="76" font-weight="bold"
 fill="{ink}">{brand["name"]}</text></g></svg>'''
        (out / f"branding/{kind}.svg").write_text(svg)


def dashboard(out, brand):
    web = out / "web"
    name = brand["name"]
    index = web / "index.html"
    html = index.read_text()
    # The feeds and sitemap describe the upstream site.
    index.write_text(html[:html.index('    <link\n      rel="alternate"')] +
                     html[html.index("    <title>"):])
    for path in ["index.html", "src/lib/i18n.ts", "src/components/layout/Layout.tsx",
                 "src/components/auth/SignInScreen.tsx", "src/components/SettingsModal.tsx",
                 "src/pages/AcpConsole.tsx"]:
        replace(web / path, {"ZeroClaw": name})
    colors = brand["colors"]
    themes = web / "src/contexts/themes.json"
    data = json.loads(themes.read_text())
    dark = next(t for t in data if t["id"] == "operator-dark")
    primary = colors["primary"]
    rgb = ",".join(str(int(primary[i:i+2], 16)) for i in (1, 3, 5))
    dark["name"] = name
    dark["preview"][:4] = [colors[k] for k in ("background", "primary", "secondary", "accent")]
    values = {"--pc-bg-base": colors["background"], "--pc-bg-sidebar": colors["background"]+"f2",
              "--pc-accent": primary, "--pc-accent-light": colors["secondary"],
              "--pc-accent-rgb": rgb, "--pc-accent-dim": f"rgba({rgb},0.3)",
              "--pc-accent-glow": f"rgba({rgb},0.1)"}
    dark["vars"].update(values)
    themes.write_text(json.dumps(data, ensure_ascii=False))
    with (web / "src/index.css").open("a") as css:
        css.write("\n:root {\n" + "".join(f"  {k}: {v};\n" for k, v in values.items()) + "}\n")


def export(out):
    out.mkdir(parents=True, exist_ok=False)
    with subprocess.Popen(["git", "archive", "HEAD"], cwd=ROOT, stdout=subprocess.PIPE) as git:
        with tarfile.open(fileobj=git.stdout, mode="r|") as archive:
            archive.extractall(out, filter="data")
    if git.returncode:
        raise RuntimeError("git archive failed")
    brand = tomllib.loads((out / "branding/brand.toml").read_text())
    artwork(out, brand)
    dashboard(out, brand)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("Usage: python branding/prepare.py NEW_DIRECTORY")
    export(Path(sys.argv[1]).resolve())
