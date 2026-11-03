---
name: eix-config-latex
description: Install TeX and the converters eix needs to render display math as terminal images.
---

# eix math rendering setup

Use when formulas show as literal `$...$` or ASCII, when `/math status` names a missing tool, or
when the user asks to enable LaTeX rendering. Install what is missing, verify with a real formula,
and report the mode eix ended up in.

Invocation requests actual setup, not just commands. Detect OS, architecture, terminal, package
manager and existing TeX tree; install only missing pieces. Ask for required elevation or conflicting
settings changes. Never bypass session permissions or replace the user's TeX distribution. Report
exact missing permissions, downloads or platform support if blocked.

## How eix renders

- Display math is compiled and rasterized, then drawn through the terminal's graphics protocol
  (Kitty, Sixel, iTerm2). A terminal without one gets 2D ASCII, which is a terminal problem, not an
  install problem.
- The fast path is `latex` then `dvipng`. When the formula is not DVI-friendly (CJK text, literal
  Unicode, TikZ, a macro from the configured preamble) eix retries with `xelatex` and converts the
  PDF with `pdftocairo`, falling back to `pdftoppm`.
- Results are cached under the OS cache directory (`~/.cache/eix/math` on typical Linux systems).
  Use `EIX_MATH_CACHE=0` for an uncached check; do not delete the user's cache.
- `/math status` names the detected mode and the reason for any fallback. Read it before and after
  installing, then verify an actual formula; status is not proof that compilation succeeded.

## Check what is there

```sh
command -v latex xelatex dvipng pdftocairo pdftoppm
kpsewhich standalone.cls amsmath.sty amssymb.sty xcolor.sty
rg -n '^\[math\]' -A 6 ~/.config/eix/config.toml 2>/dev/null
```

`standalone.cls` decides whether anything renders at all: eix's generated document uses
`\documentclass[border=1pt,varwidth]{standalone}`, so a TeX install without the extras fails before
`dvipng` is reached.

Resolve the active config from `--config` or `EIX_CONFIG`, then `EIX_CONFIG_DIR/config.toml`, then
`${XDG_CONFIG_HOME:-$HOME/.config}/eix/config.toml`. The command above checks the default path only.
Inspect environment overrides and project layers without printing unrelated settings or secrets.

## Install the toolchain

These are package candidates: verify availability on the detected release first, run only that
platform's commands and only for missing dependencies, then confirm the installed executables:

```sh
# Arch
sudo pacman -S --needed texlive-basic texlive-latex texlive-latexextra texlive-science \
  texlive-fontsrecommended texlive-xetex dvipng poppler

# Debian / Ubuntu
sudo apt install texlive-latex-base texlive-latex-recommended texlive-latex-extra \
  texlive-science texlive-fonts-recommended texlive-xetex dvipng poppler-utils

# macOS
brew install --cask basictex
brew install poppler
# Make /Library/TeX/texbin visible to the running eix process.
sudo tlmgr install standalone varwidth amsmath amsfonts xcolor dvipng \
  collection-latexrecommended collection-mathscience collection-xetex collection-langchinese
```

Use the distro package manager for distro-managed TeX, and `tlmgr` only for a tree it manages.
Skip BasicTeX installation if a working TeX tree already exists. For other platforms consult
official equivalent packages or report the blocker; do not guess installation commands.

eix loads its optional packages only when present, so a missing one turns a formula that uses it
into an ASCII fallback instead of an error. Install the set to keep rendering faithful:

```sh
kpsewhich mathtools.sty bm.sty cancel.sty mathrsfs.sty mhchem.sty siunitx.sty \
  dsfont.sty bbm.sty braket.sty upgreek.sty
```

Query each file separately so missing entries are distinguishable. Resolve files to real package
names before installing: `dsfont.sty`, for example, belongs to `doublestroke` in TeX Live. Use the
package manager that owns the TeX tree, not a second TeX distribution.

## CJK formulas

The `xelatex` path loads `xeCJK` when it exists and picks a Noto or Source Han family for text
inside formulas. Without a CJK font, Chinese in `\text{...}` renders blank rather than failing:

```sh
fc-list | rg -i 'noto sans cjk|source han'
```

Install one of those families before blaming the TeX install.

Verify `xelatex`, `unicode-math.sty`, `xeCJK.sty`, a supported CJK font and the PDF converter.
Typical additions are `texlive-lang-chinese fonts-noto-cjk` on Debian/Ubuntu and
`texlive-langchinese noto-fonts-cjk` on Arch; verify availability first. On macOS inspect installed
fonts before choosing an official Noto/Source Han font package; `fc-list` may be absent.

## Configuration

Back up and minimally merge the active config, ensuring `images = true` if disabled. Preserve
existing DPI, limits and macros; never append duplicate tables. This is a valid example, not a
reason to add a new macro:

```toml
[math]
images = true
dpi = 200
preamble = '\newcommand{\R}{\mathbb{R}}'   # TOML literal string; trusted global config only
```

`preamble` is ignored in a project layer with a warning, since TeX macros can read local files.
`EIX_MATH_DPI` overrides `dpi` and `EIX_MATH_CACHE=0` disables the cache. `/math off` and
`images = false` stop rendering entirely instead of falling back to ASCII.

After editing, use `/reload` and check `/math status`. If the running TUI retains old settings,
ask the user to reopen it; never terminate their session automatically.

## Verify

Check tool versions and mandatory TeX files, then `/math status` and a formula such as
`$$\int_0^1 x^2\,dx = \frac{1}{3}$$`. Also check `$$\text{中文}\quad x^2$$` for the CJK path.
Without TUI access, a compilation check may use an explicitly named, new directory inside the
workspace: compile the standalone document shape above with
`-interaction=nonstopmode -halt-on-error -no-shell-escape`, convert DVI using
`dvipng -T tight -D 200` or PDF using `pdftocairo -png -singlefile`, and verify a nonempty PNG.
Never create scratch output outside the workspace or remove unfamiliar files.

Report dependencies, configuration, PNG generation and terminal display separately. If interactive
access is absent, leave the display check explicitly pending. An unsupported terminal cannot gain
graphics support by installing TeX; suggest a supported terminal without changing user settings.

## Do not

- Do not enable TeX shell escape; eix's preamble and the formula source are not trusted input.
- Do not put `math.preamble` in a project config; it is dropped by design.
- Do not install a second TeX distribution next to the system one to fix a single missing `.sty`.
- Do not report success from `command -v` alone; `/math status` and one rendered formula are the
  evidence.
