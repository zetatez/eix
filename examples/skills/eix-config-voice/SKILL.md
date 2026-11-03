---
name: eix-config-voice
description: Install the local speech engine and model so eix /voice transcribes offline.
---

# eix voice setup

Use when `/voice` reports a missing engine or model, when dictation will not start, or when the user
asks to set up speech input. The job is a working `/voice` on this machine: run each step, verify
it, and report what actually happened rather than what was supposed to happen.

Invocation requests actual setup, not just a list of commands. Detect OS, architecture, package
manager, disk space and existing dependencies first; install only missing pieces. Ask for required
elevation or replacement of existing files, and never bypass session permissions. Report exact
blockers when installation, network access or platform support is unavailable.

## What the pieces are

- The TUI records audio; the daemon never opens a microphone. The recorder is a client-side
  dependency, not a server one.
- The daemon spawns `eix-asr` once per utterance and feeds it raw PCM16 mono 16 kHz on stdin.
- `eix-asr` runs one engine: `sherpa-onnx-offline` with a SenseVoice model, or `whisper-cli` with a
  `ggml-*.bin`. With both installed SenseVoice wins; for Chinese that is the difference between a
  usable transcript and invented English.
- Audio stays on the machine while `[voice] backend = "local"`. Do not add a cloud provider to fix
  a local setup.
- Local audio does not imply local text processing: refinement defaults to sending recognised
  text to the configured chat model. Disable refinement for fully local processing.

## Read the state first

```sh
command -v eix-asr; eix-asr --list-engines
command -v sherpa-onnx-offline whisper-cli parec pw-record arecord
ls ~/.local/share/eix/models/sense-voice/ 2>/dev/null
ls ~/.local/share/eix/models/*.bin 2>/dev/null
rg -n '^\[voice' -A 6 ~/.config/eix/config.toml 2>/dev/null
```

The data directory is `~/.local/share/eix` unless `EIX_DATA_DIR` says otherwise; on macOS it is
`~/Library/Application Support/eix`. Honour `XDG_DATA_HOME` on Linux as well. Resolve the active
config from `--config` or `EIX_CONFIG`, then `EIX_CONFIG_DIR/config.toml`, then
`${XDG_CONFIG_HOME:-$HOME/.config}/eix/config.toml`. The commands above show default paths only;
substitute resolved, quoted absolute paths throughout. Avoid printing unrelated settings or secrets.
`--list-engines` lists supported names, not installed runtimes or usable models.

## Install the helper

`eix-asr` is looked up on `PATH`, next to the daemon, and in `~/.local/bin`, but `make install` does
not build it. From a checkout:

```sh
cargo build --release -p eix-asr
mkdir -p ~/.local/bin
install -m 0755 target/release/eix-asr ~/.local/bin/
eix-asr --list-engines
```

Reuse a working helper first. Without a checkout, obtain a matching official artifact if available,
or build an official source checkout inside the workspace. Never run Cargo in an unrelated project
or replace eix/eixd to install the helper.

## Install the engine

Default to SenseVoice for Chinese. The following recipe is Linux-only; verify runtime wheel support
for the detected OS/architecture first. Its runtime goes into a dedicated venv because Python is often
PEP 668 protected, and `libonnxruntime.so` must sit beside the binary so the wheel's baked-in
`$ORIGIN` rpath finds it without `patchelf`:

```sh
python3 -m venv ~/.local/share/eix/sherpa-runtime
~/.local/share/eix/sherpa-runtime/bin/pip install -q sherpa-onnx-bin sherpa-onnx-core
mkdir -p ~/.local/lib/eix-asr ~/.local/bin
cp ~/.local/share/eix/sherpa-runtime/bin/sherpa-onnx-offline ~/.local/lib/eix-asr/
cp ~/.local/share/eix/sherpa-runtime/lib/python*/site-packages/sherpa_onnx/lib/libonnxruntime.so \
  ~/.local/lib/eix-asr/
ln -s ~/.local/lib/eix-asr/sherpa-onnx-offline ~/.local/bin/sherpa-onnx-offline
sherpa-onnx-offline --help >/dev/null && echo runtime ok
```

Only copy/link to absent destinations; reuse existing working installations. For other platforms
use an official matching runtime and its library layout, not the Linux `.so` recipe. Ensure the
runtime is visible to the daemon's PATH. Do not silently change engines on an unsupported platform.

Then the model, 239 MB, both files in one directory:

```sh
mkdir -p ~/.local/share/eix/models/sense-voice
cd ~/.local/share/eix/models/sense-voice
B=https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main
curl -fL --retry 5 -C - -o model.int8.onnx "$B/model.int8.onnx"
curl -fL --retry 5 -C - -o tokens.txt "$B/tokens.txt"
sha256sum model.int8.onnx tokens.txt
wc -c model.int8.onnx
```

Expect `c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51` for the model and
`f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc` for the tokens, at 239233841
bytes. A truncated ONNX file fails with `Protobuf parsing failed`, and eix treats a short file as
missing, so verify before calling the step done.

Reuse files with matching checksums; resume only a known partial download, never overwrite an
unfamiliar model. Announce the download size first. On macOS use `shasum -a 256`.

Whisper is the fallback for English-only work: install `whisper-cli` from the distribution
(`whisper-cpp` on Arch; elsewhere build it, the release page ships source only) and fetch one model:

```sh
mkdir -p ~/.local/share/eix/models
curl -fL -o ~/.local/share/eix/models/ggml-base.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin
```

Ask before downloading a second engine when one already works. Two engines do not compete: the
stronger one silently wins, which makes a whisper-only test misleading.

## Configuration

Back up the active config, then merge keys into existing tables, without duplicate headers or
replacing unrelated settings. For this fully local setup ensure:

```toml
[voice]
enabled = true
backend = "local"

[voice.refine]
enabled = false           # no chat-model processing of recognised text
```

Prefer `parec` (PipeWire/PulseAudio), then `pw-record`, then `arecord`. After editing the config run
`/reload`; the engine and model are re-resolved on every start, so no restart is needed.

Preserve language, vocabulary and working capture/local overrides. Explicit model paths must be
absolute (`model_dir` does not expand `~`). Install a missing Linux recorder using the detected
distribution: `pulseaudio-utils` or `alsa-utils` on Debian/Ubuntu, `libpulse` or `alsa-utils` on Arch.
Verify package availability first. Install `python3-venv` on Debian/Ubuntu if venv support is absent.
On macOS no recorder is auto-detected: configure a supported recorder explicitly only after
verifying raw little-endian PCM16 mono 16 kHz on stdout; otherwise report capture as blocked.

## Verify

Ask before opening the microphone for a test. Without interactive TUI access, perform dependency
checks and explicitly leave the recording/transcription check pending. Do not treat bytes or
`--list-engines` output as successful recognition.

- `eix-asr --list-engines`, `command -v sherpa-onnx-offline`, the model checksum, and the resolved
  data directory.
- A recorder that produces bytes:
  `timeout 2 arecord -q -t raw -f S16_LE -r 16000 -c 1 - | wc -c` (or the configured command)
  reports a plausible count, not zero.
- `/voice` in the TUI shows a level meter, and one short utterance produces a transcript. Say what
  was spoken and what came back.
- When the transcript is empty, check resolution order before touching config: engine on `PATH`,
  model under the data directory, then the `[voice.local]` overrides.

## Do not

- Do not add a cloud provider, an API key, or `eix auth` entry to make a local setup work; that
  changes what the feature is.
- Do not `pip install --break-system-packages`; use the venv.
- Do not delete a working model to try another, and do not point `model_dir` at a file that does not
  exist.
- Do not claim dictation works from an install you never saw transcribe.
