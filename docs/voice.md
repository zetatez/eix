# Voice input

For installation, model download, configuration and troubleshooting, see
[voice-setup.md](./voice-setup.md). This page is the reference for the helper
protocol, RPC methods and event shapes.

Speech-to-text is available by default, but nothing happens on its own: audio
is only captured after the user asks for `/voice`, and an idle session never
opens a microphone. Once asked, the client captures audio, the daemon owns the
recognition session, and text arrives as ordinary events. The split is
deliberate: capture needs a device the daemon must not touch, and the engine
choice should not change the client.

```toml
[voice]
enabled = true
backend = "local"  # or "cloud"
```

For the cloud backend, keep the key out of the config file:

```sh
eix auth login asr.transcribe
```

The slot follows `[voice.cloud] provider` (`asr.deepgram`, `asr.openai`,
`asr.transcribe`, `asr.custom`), and `[voice.cloud] credential` overrides it.
Pick the provider from what your gateway actually routes: `deepgram` and
`openai` need a vendor channel for their own models, while `transcribe` needs
only a one-shot transcription route.

## Backends

### `local`

The daemon spawns the helper once per utterance, writes raw PCM16
little-endian mono 16 kHz to its stdin, and reads one JSON object per line from
its stdout:

```text
{"type":"partial","text":"hel","stable_len":0}
{"type":"final","text":"hello","words":[]}
{"type":"error","kind":"unavailable","message":"no model"}
```

`stable_len` counts the characters of `text` that earlier partials already
agreed on. The UI renders that prefix normally and the rest dimmer; a helper
that cannot report it sends `0`, and the client replaces the whole line each
time.

The local engines are batch decoders, so a partial is a re-decode of the audio
heard so far, about one per second with SenseVoice. The final reuses the last
re-decode when it covered the whole utterance, which is why stopping costs one
model load less than re-decoding from scratch.

Nothing needs configuring beyond `[voice] enabled = true`. The helper is found
on `PATH`, next to `eixd`, or in `~/.local/bin`. The engine follows what is
installed: SenseVoice (`<data-dir>/models/sense-voice/model.int8.onnx`) when
present, because it is far stronger on Chinese than a whisper model small
enough to dictate with, otherwise the largest `ggml-*.bin` in
`<data-dir>/models`. A `model_dir` ending in `.onnx` selects SenseVoice even
when that default is absent, so a configured model is never handed to whisper.
The language is detected. `[voice.local] command`,
`model_dir`, `engine` and `args` each override one of those guesses. `args`
replaces the arguments derived from `engine`, but `--model` and `--language`
are still appended when missing, so a stale `args` cannot leave the helper
without a model.

SenseVoice is the stronger engine for Chinese. It needs `sherpa-onnx-offline`
on `PATH` plus one download:

```sh
mkdir -p ~/.local/share/eix/models/sense-voice
cd ~/.local/share/eix/models/sense-voice
B=https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main
curl -L -O $B/model.int8.onnx -O $B/tokens.txt
```

`model.int8.onnx` is 239 MB and the ONNX runtime rejects a truncated one with
`Protobuf parsing failed`, so verify the checksum before relying on it:

```sh
sha256sum model.int8.onnx
# c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51
```

Until both files are present the engine stays on whisper. A file that exists but
is short is treated as missing, so a broken download degrades to whisper instead
of failing at the first utterance.

Measured on the published `zh.wav` / `en.wav` test clips on one laptop core:
SenseVoice decodes at about 0.02 RTF (120 ms for 5.6 s of speech) and peaks
around 380 MB RSS; `ggml-base.bin` peaks around 285 MB. The process is spawned
per utterance, so the first syllable of a session also pays model load, roughly
0.7 s for SenseVoice. Whisper-base transcribes the Chinese clip as English
word salad; SenseVoice gets it right.

The daemon passes `--protocol eix-asr/1 --rate 16000`, plus `--language` when
`[voice] language` is set. Keeping ONNX Runtime and whisper out of this binary
is what lets the default build stay free of C++ toolchains.

### `cloud`

Two transports, picked by `[voice.cloud] provider`. `deepgram`, `openai` and
`custom` open one WebSocket per utterance and forward audio as it arrives: raw
PCM16 frames for Deepgram, `input_audio_buffer.append` messages for the
OpenAI-shaped providers, and the audio end marker (`CloseStream` or
`input_audio_buffer.commit`) at `finish`. A `Cancel` closes the socket at once
and publishes the hypothesis heard so far as an interim final, so cancelling
keeps the words already on screen.

Both socket providers are vendor-shaped, so they need an upstream channel that
carries that vendor's models. A gateway that routes only file transcription has
neither: `deepgram` answers `404 no deepgram channel` on `/v1/listen`, and
`openai` fails the handshake (`502 websocket: bad handshake`) unless a
`gpt-realtime`-class model is configured. Check the routed models before
choosing a provider; where only one-shot transcription is available,
`transcribe` is the path that works.

The query asks for the canonical layout (`encoding=linear16`,
`sample_rate=16000`, `channels=1`, `punctuate=true`) so the endpoint does not
fall back to telephony audio. The provider protocol decides the shape:

- Deepgram: `Results` events, where `is_final` commits a segment; final
  transcripts also carry `results.channels[0].alternatives[0].transcript` and
  `.words`.
- OpenAI realtime: `transcription_session.update` sets `pcm16` input and the
  model, `input_audio_transcription.delta` extends the hypothesis and
  `.completed` ends the utterance.
- A plain HTTP gateway (the `custom` provider) speaks the OpenAI shape.

`transcribe` is the other transport: the audio is buffered and uploaded once, as
a WAV form field on `POST /v1/audio/transcriptions`, when the speaker stops. It
is what a gateway without a listening socket can serve, so `caps.partials` is
false for it: the transcript arrives a few seconds after release, with no
preview while talking. `model` and `language` travel in the form, and the
endpoint is used exactly as configured, so a gateway that matches the path
strictly still routes it.

```toml
[voice]
backend = "cloud"

[voice.cloud]
provider = "transcribe"
endpoint = "http://127.0.0.1:3210/v1/audio/transcriptions"
model = "qwen/qwen3-asr-flash"
# The key comes from `eix auth login asr.transcribe` unless `credential` names
# another slot.
```

`qwen/qwen3-asr-flash` is the one-shot model this has been exercised against.
The TUI's `/model` picker lists what the gateway routes; any ASR route there
works as long as it accepts the WAV upload on that path.

`asr.partial` is published for every hypothesis, so `caps.partials` is true for
the socket providers and the local backend. `stable_len` counts the characters
earlier partials already agreed on: the UI paints that prefix normally and the
rest dimmer. Partials never enter the input buffer; only `asr.final` writes
there.

## Rewriting the transcript

A small local engine is fast and cheap but mishears identifiers, file names and
punctuation, and dictation itself repeats words, abandons sentences and jumps
between topics. `[voice.refine] enabled = true` sends a finished dictation
through a chat model once the microphone closes, so the input box receives
cleaned text without a bigger acoustic model:

```toml
[voice.refine]
enabled = true
model = "openai/gpt-4o-mini"   # empty uses the default model
timeout_ms = 8000
prompt = "Prefer British spelling, and spell the product as eix."
```

`model` and `prompt` are both optional: an empty `model` uses the configured
default model, and `prompt` is appended to the built-in instructions rather than
replacing them, so it is the place for domain vocabulary, naming rules and tone.

The built-in instructions fix misheard words from context, restore punctuation,
drop fillers and stutters, collapse pause-induced repetitions, and join the
fragments of a broken train of thought into complete sentences. They forbid
answering a question, adding facts, dropping a request or summarising, and
keep the speaker's language and order of ideas.

The rewrite is one non-streaming completion with no tools, and it is the only
part of dictation that touches the provider. It never blocks correctness: on
timeout, provider error, empty output, or output that is unusable as an edit
(fenced or quoted wrapping, more than three times the transcript length, or a
summary that keeps under a quarter of a long transcript), the raw transcript is
published instead and `asr.final` carries `degraded: true`. Output identical to
the transcript means it was already clean: that is a successful pass, not a
degraded one. Partial hypotheses are never rewritten, so interim text stays
exactly what the engine heard.

`degraded` is thus about the edit, not about what was heard: `false` means the
text you see is either the model's edit or the transcript it agreed with.

## Protocol

## Dictation in the TUI

There is no separate voice client: the normal TUI owns the microphone and
writes into the prompt like typing does.

- `Ctrl-m` is the default dictation key and the only one bound out of the box.
  Holding a key to dictate is opt-in: bind `[keys] voice = "leader m"` and that
  chord dictates while the key is down and stops on release. It needs the kitty
  keyboard protocol's event-type reporting; without it the key falls back to a
  toggle (second press stops) and `max_utterance_ms` bounds a session left
  running by accident. A leader chord only reaches the microphone from normal
  mode; `[keys] voice = "Ctrl-o"` gives a global hold-to-dictate key while the
  prompt is in insert mode.
- `Ctrl-m` toggles dictation instead of holding it: one press opens the
  microphone, the next one closes it, exactly like `/voice`. It works in every
  mode, so it is the key to use while the prompt is in insert mode or when the
  terminal reports no key releases. `[keys] voice_toggle` moves it. A terminal
  that cannot disambiguate escape codes sends `Ctrl-m` as a plain `Enter`, so
  there configuring `voice` (or `/voice`) stays the way to dictate.
- While capture is open a popup above the prompt draws the last two seconds as
  a waveform and shows the current level in its title. A flat trace means the
  speech gate is not being crossed, which is the common case when the wrong
  input device is selected.
- `/voice` starts listening. Speech opens an utterance (`asr.start`), audio is
  sent in 100 ms batches (`asr.pcm`), silence closes it (`asr.finish`), and the
  next sentence starts a new one without re-arming.
- `/voice off` stops; `/voice file PATH` transcribes raw PCM16 mono 16 kHz or a
  matching WAV file through the same path.
- The statusline shows a `mic ▮▮▮` level meter while capture runs.

Capture shells out to the first recorder found on `PATH` (`parec`,
`pw-record`, then `arecord`), so no audio crate is needed. Override it with
`[voice.capture] command`. Segmentation is energy based and needs no tuning.
`threshold` defaults to an RMS of 0.004 and acts as a floor, not a fixed cut:
the gate rises to 1.6 times the room level it measures, so a fan or a laptop
hum cannot open an utterance on its own while a soft voice still can. Sound
must also hold the gate for 60 ms, which is what keeps a click or a key tap
from being recorded, and an utterance ends after `silence_ms` (800 by
default) of quiet; `max_utterance_ms` stops one that never goes quiet. Raise
`threshold` only if noise still opens an utterance, or lower it if a quiet
voice is missed.

| Method | Params | Result |
| --- | --- | --- |
| `asr.start` | `session_id?` | `utterance_id`,  `format`,  `caps`,  `backend` |
| `asr.pcm` | `utterance_id`,  `pcm`  (base64) | `bytes`  (utterance total) |
| `asr.finish` | `utterance_id` | `ok` |
| `asr.cancel` | `utterance_id` | `ok` |
| `asr.status` | `utterance_id` | `bytes`, or `null` once finished |

`POST /asr/{utterance_id}/pcm` takes the same audio as a raw body, with either
`Content-Length` or `Transfer-Encoding: chunked`. Use it when base64 in JSON is
too expensive; the capture loop sends one chunk per 100 ms.

Audio must be PCM16, mono, 16 kHz. Odd lengths and other formats are rejected
with `invalid_params`, since silently resampling would hide a capture bug.

## Events

Events share the existing `/events` stream:

- `asr.partial`:  `{seq, text, stable_len}`.
- `asr.final`:  `{seq, text, words, speaker, degraded, interim}`.
- `asr.overrun`:  `{seq, dropped_ms}` when the engine fell behind and audio
  was dropped.
- `asr.error`:  `{seq, kind, message, retryable}`.

`seq` is monotonic per utterance. `interim: true` marks a final produced by a
cancel or a dropped stream: render it, but do not treat the utterance as
complete. `degraded: true` means the text is usable but a second pass failed.

One utterance is capped at five minutes of audio and 1 MiB per chunk.
