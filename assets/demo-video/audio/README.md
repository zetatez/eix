# eix demo audio (6:00 bed)

All sound is synthesised locally with numpy + ffmpeg; nothing is downloaded.

Regenerate everything (deterministic, ~4 s):

    python3 assets/demo-video/audio/synth.py

Writes `bed.wav` (360 s pad, D minor → B♭ → F → C), `stings.wav` (0.4 s swell),
`end.wav` (2 s resolve) and `mix.wav` (bed + stings at 15/50/95/140/185/230/
270/310/340 s + the resolve at 340 s, 2 s fade-in, 3 s fade-out). Levels are
measured by `loudnorm` and rescaled, never hand-tuned; see `LOUDNESS.txt`.

    ffmpeg -hide_banner -nostats -i mix.wav -af loudnorm=print_format=json -f null -
