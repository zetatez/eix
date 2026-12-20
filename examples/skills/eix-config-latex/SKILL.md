---
name: eix-config-latex
description: Set up eix math images: TeX, PNG converters and optional Chinese fonts.
---

# Math image setup

Use when enabling LaTeX images or fixing a rendering fallback. Install only missing dependencies;
ask before elevation or conflicting changes. Do not replace a working TeX tree or terminal settings.

## Detect

- Check OS, package manager, existing TeX distribution and terminal graphics support. `/math status`
  supplies mode/fallback evidence when TUI access exists; an ASCII-only terminal is not an install bug.
- Resolve config: `--config`/`EIX_CONFIG`, then `EIX_CONFIG_DIR/config.toml`, then
  `${XDG_CONFIG_HOME:-$HOME/.config}/eix/config.toml`. Inspect relevant keys without dumping secrets.
- Check `latex`, `dvipng`, `xelatex`, `pdftocairo`/`pdftoppm`. Query TeX files individually with
  `kpsewhich`: `standalone.cls`, `varwidth.sty`, `amsmath.sty`, `amssymb.sty`, `xcolor.sty`.

## Install missing pieces

Use the manager owning the TeX tree: distro packages for distro TeX, `tlmgr` only for its own tree.
Verify package names on the actual release before installing a missing subset:

| Platform | Package candidates |
| --- | --- |
| Arch | `texlive-basic`, `texlive-latex`, `texlive-latexextra`, `texlive-science`, `texlive-fontsrecommended`, `texlive-xetex`, `dvipng`, `poppler` |
| Debian/Ubuntu | `texlive-latex-base`, `texlive-latex-recommended`, `texlive-latex-extra`, `texlive-science`, `texlive-fonts-recommended`, `texlive-xetex`, `dvipng`, `poppler-utils` |
| macOS | BasicTeX only if no TeX tree exists; Homebrew `poppler`; `tlmgr` packages for the missing TeX files and `dvipng` |

Ensure the running eix process sees installed binaries; macOS TeX normally uses `/Library/TeX/texbin`.
CJK needs `unicode-math.sty`, `xeCJK.sty`, XeLaTeX and a supported Noto Sans CJK/Source Han font.
Candidates: Debian `texlive-lang-chinese fonts-noto-cjk`; Arch `texlive-langchinese noto-fonts-cjk`.
Check fonts using available platform tools; `fc-list` is not guaranteed on macOS.
Install optional math packages only when the formulas need them, resolving file names to packages
(e.g. `dsfont.sty` belongs to TeX Live `doublestroke`). Consult official docs for other platforms.

## Configure

Back up and minimally merge the active config: enable images, preserve existing DPI, limits and
macros, and avoid duplicate tables. This is valid TOML, not a request to insert a new macro:

```toml
[math]
images = true
dpi = 200
preamble = '\newcommand{\R}{\mathbb{R}}'
```

`preamble` is trusted-global-only; project layers drop it. `EIX_MATH_DPI` overrides DPI,
`EIX_MATH_CACHE=0` disables cache for a check, and `/math off` disables rendering entirely.
Use `/reload`, then check status; if settings remain stale, ask to reopen the TUI, never kill it.

## Verify

Check a formula such as `$$\int_0^1 x^2\,dx=\frac{1}{3}$$`, and `$$\text{中文}\quad x^2$$` for CJK.
Without TUI access, an allowed compilation check may use a new named directory inside the workspace:
compile a `standalone` document with the checked packages using
`-interaction=nonstopmode -halt-on-error -no-shell-escape`, then `dvipng -T tight -D 200` for DVI or
`pdftocairo -png -singlefile` for PDF. Verify a nonempty PNG. No shell escape or cache deletion.
Report dependencies, config, PNG generation and terminal display separately; mark unobserved display
pending. Installing TeX cannot add graphics support to an unsupported terminal.
