#!/usr/bin/env python3
"""Synthesise the eix demo bed, transition sting and end resolve.

Everything is generated locally: numpy writes the samples, ffmpeg filters and
measures. Nothing is downloaded.

    python3 assets/demo-video/audio/synth.py

The bed is D minor -> B-flat -> F -> C, one chord per scene group, built from
detuned sine partials with a slow amplitude drift so it reads as a pad rather
than a tone. No lead melody: it sits under subtitles.
"""

from __future__ import annotations

import json
import subprocess
import sys
import wave
from pathlib import Path

import numpy as np

SR = 48_000
DUR = 360.0
HERE = Path(__file__).resolve().parent

# Chord windows overlap by 12 s and are crossfaded, so the pad never cuts.
CHORDS = [
    (0.0, 101.0, (50, 53, 57), 38),    # D minor: D3 F3 A3 + D2
    (89.0, 191.0, (46, 50, 53), 34),   # B-flat:  Bb2 D3 F3 + Bb1
    (179.0, 276.0, (41, 45, 48), 29),  # F:       F2 A2 C3 + F1
    (264.0, 360.0, (48, 52, 55), 36),  # C:       C3 E3 G3 + C2
]

FADE = 12.0
DETUNE = 0.0023
HARMONICS = ((1, 1.0), (2, 0.14), (3, 0.05))
WIDTH = int(0.012 * SR)

TARGET_BED_LUFS = -18.0
STING_PEAK_DBFS = -14.0
END_PEAK_DBFS = -12.0
TARGET_TRUE_PEAK = -1.5
BAND_LIMIT = "aformat=sample_fmts=s16:channel_layouts=stereo"


def midi_hz(note):
    return 440.0 * 2.0 ** ((note - 69.0) / 12.0)


def smoothstep(x):
    x = np.clip(x, 0.0, 1.0)
    return x * x * (3.0 - 2.0 * x)


def synth_bed():
    n = int(SR * DUR)
    out = np.zeros((n, 2), dtype=np.float32)
    level = np.zeros(n, dtype=np.float32)
    for start, end, notes, sub in CHORDS:
        i0, i1 = int(start * SR), int(end * SR)
        t = (np.arange(i1 - i0, dtype=np.float64) / SR)
        env = smoothstep(t / FADE) * smoothstep((t[-1] - t) / FADE)
        mono = np.zeros(t.shape, dtype=np.float64)
        for voice, note in enumerate((*notes, sub)):
            amp = 0.9 if voice < 3 else 0.55
            base = midi_hz(note)
            drift = 0.92 + 0.08 * np.sin(2 * np.pi * t / (13.0 + voice))
            phase = 2 * np.pi * base * t
            voice_sum = np.zeros(t.shape, dtype=np.float64)
            for harmonic, weight in HARMONICS:
                voice_sum += weight * np.sin(harmonic * phase)
            mono += amp * drift * voice_sum
        mono *= env
        out[i0:i1, 0] += mono.astype(np.float32)
        out[i0:i1, 1] += np.roll(mono, WIDTH).astype(np.float32)
        level[i0:i1] += env.astype(np.float32)
    level = np.maximum(level, 0.15)
    out /= level[:, None]
    return out


def envelope(n, attack, release):
    t = np.arange(n, dtype=np.float64) / SR
    return smoothstep(t / attack) * smoothstep((n / SR - t) / release)


def synth_swell():
    """~0.4 s soft swell on a D minor triad: marks a scene boundary."""
    n = int(0.4 * SR)
    t = np.arange(n, dtype=np.float64) / SR
    sig = np.zeros(n, dtype=np.float64)
    for note, amp in ((69, 0.5), (65, 0.35), (62, 0.4)):
        f = midi_hz(note)
        sig += amp * np.sin(2 * np.pi * f * t)
        sig += 0.08 * amp * np.sin(4 * np.pi * f * t)
    sig *= envelope(n, 0.12, 0.24)
    return np.stack([sig, sig], axis=1).astype(np.float32)


def synth_end():
    """2 s resolve on a D minor add-9: slower and lower than a swell."""
    n = int(2.0 * SR)
    t = np.arange(n, dtype=np.float64) / SR
    sig = np.zeros(n, dtype=np.float64)
    for note, amp in ((38, 0.45), (50, 0.4), (57, 0.3), (64, 0.18)):
        f = midi_hz(note)
        sig += amp * np.sin(2 * np.pi * f * t)
        sig += 0.1 * amp * np.sin(4 * np.pi * f * t)
    sig *= envelope(n, 0.55, 1.3)
    return np.stack([sig, sig], axis=1).astype(np.float32)


def peak(x):
    return float(np.max(np.abs(x))) or 1.0


def write_wav(path, data):
    pcm = np.clip(data, -1.0, 1.0)
    pcm = (pcm * 32767.0).astype("<i2")
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(2)
        handle.setsampwidth(2)
        handle.setframerate(SR)
        handle.writeframes(pcm.tobytes())


def read_wav(path):
    with wave.open(str(path), "rb") as handle:
        frames = handle.readframes(handle.getnframes())
    return np.frombuffer(frames, dtype="<i2").astype(np.float32).reshape(-1, 2) / 32767.0


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", *args], check=True)


def measure(path):
    proc = subprocess.run(
        ["ffmpeg", "-hide_banner", "-nostats", "-i", str(path),
         "-af", "loudnorm=print_format=json", "-f", "null", "-"],
        capture_output=True, text=True, check=True,
    )
    text = proc.stderr
    report = json.loads(text[text.rfind("{"): text.rfind("}") + 1])
    return float(report["input_i"]), float(report["input_tp"])


def scale_to_lufs(path, target):
    before, _ = measure(path)
    data = read_wav(path)
    data *= 10.0 ** ((target - before) / 20.0)
    write_wav(path, data)
    return before, target


def scale_to_peak(path, dbfs):
    data = read_wav(path)
    data *= 10.0 ** (dbfs / 20.0) / peak(data)
    write_wav(path, data)


def render(name, data, chain):
    raw = HERE / (name + "_raw.wav")
    write_wav(raw, data / peak(data))
    out = HERE / (name + ".wav")
    ffmpeg("-i", str(raw), "-af", chain, "-ar", str(SR), str(out))
    raw.unlink()
    return out


def main():
    bed_path = render("bed", synth_bed(), "highpass=f=25,lowpass=f=2400:p=2," + BAND_LIMIT)
    before, after = scale_to_lufs(bed_path, TARGET_BED_LUFS)
    print("bed: %.2f LUFS -> %.2f LUFS" % (before, after), flush=True)

    sting_path = render("stings", synth_swell(), "lowpass=f=3500:p=2," + BAND_LIMIT)
    scale_to_peak(sting_path, STING_PEAK_DBFS)
    end_path = render("end", synth_end(), "lowpass=f=3000:p=2," + BAND_LIMIT)
    scale_to_peak(end_path, END_PEAK_DBFS)

    bed = read_wav(bed_path)
    swell = read_wav(sting_path)
    resolve = read_wav(end_path)
    mix = bed.copy()
    for at in (15, 50, 95, 140, 185, 230, 270, 310, 340):
        start = int(at * SR)
        mix[start:start + len(swell)] += swell
    start = int(340 * SR)
    mix[start:start + len(resolve)] += resolve

    n = len(mix)
    mix *= smoothstep(np.arange(n, dtype=np.float32) / (2.0 * SR))[:, None]
    mix *= smoothstep((n - np.arange(n, dtype=np.float32)) / (3.0 * SR))[:, None]

    mix_path = HERE / "mix.wav"
    write_wav(mix_path, mix)
    _, true_peak = measure(mix_path)
    if true_peak > TARGET_TRUE_PEAK:
        write_wav(mix_path, read_wav(mix_path) * 10.0 ** ((TARGET_TRUE_PEAK - true_peak) / 20.0))
    print("mix: true peak %.2f dBTP" % min(true_peak, TARGET_TRUE_PEAK), flush=True)
    print("wrote bed.wav stings.wav end.wav mix.wav", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
