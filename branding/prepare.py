"""Export a clean distribution from Git HEAD. Never write into a live checkout."""
import io
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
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
    replace(web / "src/components/auth/SignInScreen.tsx", {
        'className="min-h-screen flex items-center justify-center"':
            'className="min-h-screen flex items-center justify-center p-4"',
        "surface-panel p-8 w-full": "surface-panel p-5 sm:p-8 w-full",
        "mb-2 text-gradient-blue": "mb-2 text-pc-accent",
    })
    for path in ("src/hooks/useAuth.test.ts", "src/components/auth/SignInScreen.test.ts"):
        replace(web / path, {"signed out of ZeroClaw.": f"signed out of {name}."})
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
    values["--pc-text-muted"] = "#9caabd"
    dark["vars"].update(values)
    themes.write_text(json.dumps(data, ensure_ascii=False))
    with (web / "src/index.css").open("a") as css:
        css.write("\n:root {\n" + "".join(f"  {k}: {v};\n" for k, v in values.items()) + "}\n")


def applications(out, brand):
    name = brand["name"]
    # Only presentation catalogues. Preserve executable names, Fluent keys and variables.
    for directory in ("crates/zeroclaw-i18n/locales", "apps/zerocode/locales"):
        for path in (out / directory).glob("*/*.ftl"):
            text = path.read_text()
            updated = text.replace("ZeroClaw", name).replace("ZeroCode", name + " Code")
            if updated != text:
                path.write_text(updated)
    # Match the exported catalogue in the upstream presentation assertions only.
    replace(out / "crates/zeroclaw-i18n/src/lib.rs", {
        'success.contains("ZeroClaw")': f'success.contains("{name}")',
        '["WeChat", "ZeroClaw"]': f'["WeChat", "{name}"]',
        '&["ZeroClaw"][..]': f'&["{name}"][..]',
        'contains("ZeroClaw gateway is already running")':
            f'contains("{name} gateway is already running")',
    })
    apps = out / "apps"
    for path in ("tauri/tauri.conf.json", "tauri/src/lib.rs", "tauri/src/tray/icon.rs",
                 "tauri/src/tray/menu.rs", "tauri/src/tray/mod.rs", "zerocode/src/main.rs",
                 "zerocode/src/enroll.rs", "zerocode/src/config_manager.rs",
                 "zerorelay/src/main.rs", "zerorelay/src/frontdoor.rs"):
        replace(apps / path, {"ZeroClaw": name})
    replace(apps / "zerocode/src/zerocode_pane.rs",
            {'visible.contains("ZeroCode")': f'visible.contains("{name} Code")'})
    # Keep the TLS protocol identifier intact.
    replace(apps / "zerorelay/src/frontdoor_assets.rs", {"ZeroClaw ": name + " "})
    replace(apps / "tauri/splash/index.html", {
        "ZeroClaw": name,
        '<div class="mark">🦀</div>': '<img src="logo.svg" width="72" height="72" alt="">',
        "#0e1116": brand["colors"]["background"], "#2f81f7": brand["colors"]["secondary"],
    })
    # Explicit opt-in template. Existing workspaces and core fallback prompts stay intact.
    (out / "branding/IDENTITY.md").write_text(f"# Identity\n\nMy name is {name}.\n")


def distribution(out, brand):
    name = brand["name"]
    repo = brand["repository"]
    book = out / "docs/book"
    replace(book / "book.toml", {
        "ZeroClaw Docs": name + " Docs", "the ZeroClaw personal": "the " + name + " personal",
        "github.com/zeroclaw-labs/zeroclaw": "github.com/" + repo,
    })
    replace(book / "theme/pc-enhance.js", {">ZeroClaw</div>": f">{name}</div>"})
    replace(book / "src/introduction.md", {"# ZeroClaw": f"# {name}",
            "ZeroClaw is an agent runtime": f"{name} is built on ZeroClaw, an agent runtime",
            "New to ZeroClaw": f"New to {name}"})
    with (out / "Dockerfile").open("a") as docker:
        docker.write(f'\nLABEL org.opencontainers.image.title="{name}"\n'
                     f'LABEL org.opencontainers.image.source="https://github.com/{repo}"\n')
    (out / "branding/image.txt").write_text(f"ghcr.io/{repo.lower()}\n")
    (out / "branding/command.txt").write_text(name.lower() + "\n")
    (out / "branding/banner.txt").write_text(f"❯_  {name}  ·  Powered by ZeroClaw\n")
    # Cargo and the desktop supervisor still rely on the original binary name.
    (out / "branding/compose.yaml").write_text(
        f"services:\n  agent:\n    image: ghcr.io/{repo.lower()}:local\n"
        "    build:\n      context: ..\n      target: release\n")


def checkout_snapshot(repo, out):
    """Materialize HEAD without reading or updating the user's staging area."""
    out = out.absolute()
    out.mkdir(parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(os.environ, GIT_INDEX_FILE=str(Path(tmp).resolve() / "index"))
        subprocess.run(["git", "read-tree", "HEAD"], cwd=repo, env=env, check=True)
        subprocess.run(["git", "checkout-index", "--all", f"--prefix={out}/"],
                       cwd=repo, env=env, check=True)
    # Reject external links before the branding steps open any exported file.
    root = out.resolve()
    for path in out.rglob("*"):
        if path.is_symlink() and (path.readlink().is_absolute() or
                                  not path.resolve().is_relative_to(root)):
            raise ValueError(f"Unsafe export link: {path.relative_to(out)}")


def export(out):
    checkout_snapshot(ROOT, out)
    brand = tomllib.loads((out / "branding/brand.toml").read_text())
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9-]*", brand["name"]):
        raise ValueError("Invalid product command name")
    if not re.fullmatch(r"[\w.-]+/[\w.-]+", brand["repository"]):
        raise ValueError("Invalid repository slug")
    artwork(out, brand)
    dashboard(out, brand)
    applications(out, brand)
    distribution(out, brand)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("Usage: python branding/prepare.py NEW_DIRECTORY")
    export(Path(sys.argv[1]))
