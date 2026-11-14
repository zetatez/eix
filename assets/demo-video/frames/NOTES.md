# Frames: how these were made

- **Fonts**: Source Han Sans CN (Bold/Regular) for Chinese, Source Code Pro for
  mono. Both already installed; nothing downloaded.
- **ffmpeg**: 9.0.2 at `/usr/bin/ffmpeg`. Not needed here - PIL rasterised; the
  assembly step owns the encode.
- **Route**: PIL mock, not live capture. The TUI runs headless under tmux, but
  each scene needs a different daemon state (board mid-dispatch, pending
  approval card, held write lock) that cannot be produced deterministically
  offline. Labels, glyphs and colours were read from the product source:
  `task_picker_items()` marks (`[ ]`/`[~]`/`[x]`), board details `leased: ...`
  and `mode <x> (<source>)`, git hints `Space/s stage · u unstage` and
  `Enter lines · o opens · Esc back`, `approval policy is ask`,
  worker tile `~N +M`, and `dark-eix`'s palette from
  `crates/eix-core/src/config/theme_data.rs`.
- **Colours**: 28 presets, 8 light/dark pairs (ayu, eix, everforest, github,
  gruvbox, modus, ocean, solarized); the rest standalone.
- **Scene 7**: a representative sample, not all 28. **Scene 4**: leases show as
  `leased: <paths>`; no per-file "held by" badge exists, so that line annotates.
- **No UI bugs found** while reading these views.
