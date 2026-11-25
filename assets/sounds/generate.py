#!/usr/bin/env python3
"""agent-swarm's notification sounds, synthesized from scratch (no samples,
no third-party audio): additive and FM bells, an electric piano, a marimba,
a plucked string, water drops, through a small stereo reverb.

    python3 -I assets/sounds/generate.py OUT_DIR

writes OUT_DIR/<name>.wav (48 kHz, 16 bit, stereo), or only the named ones.
`assets/sounds/build.sh` encodes them to the .oga files the binary embeds
(a new sound also goes into BUNDLED_SOUNDS in src/core/notify.rs; a test
checks the two agree). Standard library only; deterministic (same output
every run, for a given libm and libvorbis).
"""

import math
import os
import random
import struct
import sys
import wave

RATE = 48000
TAU = 2 * math.pi


def hz(midi):
    """Frequency of a MIDI note number (69 = A4 = 440 Hz)."""
    return 440.0 * 2 ** ((midi - 69) / 12)


def n(name):
    """MIDI number of a note name: C4 = 60, 'F#5', 'Bb3'."""
    steps = {"C": 0, "D": 2, "E": 4, "F": 5, "G": 7, "A": 9, "B": 11}
    i, s = 1, steps[name[0]]
    while name[i] in "#b":
        s += 1 if name[i] == "#" else -1
        i += 1
    return 12 * (int(name[i:]) + 1) + s


def attack(t, ms):
    """A click-free onset: sin^2 from 0 to 1 over `ms`."""
    a = ms / 1000
    return 1.0 if t >= a else math.sin(0.5 * math.pi * t / a) ** 2


# ----- voices: each returns a list of mono samples ---------------------------


def partials(f, dur, parts, tau, onset_ms=2.0, shimmer=0.0):
    """Additive voice: `parts` = (ratio, amplitude, decay divisor); each
    partial decays with tau / divisor. `shimmer` detunes a twin of every
    partial (a slow beat, like a real bell)."""
    out = []
    for i in range(int(dur * RATE)):
        t = i / RATE
        s = 0.0
        for ratio, amp, div in parts:
            env = amp * math.exp(-t * div / tau)
            if env < 1e-5:
                continue
            w = TAU * f * ratio * t
            if shimmer:
                s += env * 0.5 * (math.sin(w * (1 + shimmer)) + math.sin(w * (1 - shimmer)))
            else:
                s += env * math.sin(w)
        out.append(s * attack(t, onset_ms))
    return out


SOFT_BELL = [(1.0, 1.0, 1.0), (2.0, 0.32, 1.9), (3.0, 0.12, 2.8), (4.2, 0.07, 3.6), (5.4, 0.035, 4.6)]
GLOCKEN = [(1.0, 1.0, 1.0), (2.76, 0.30, 2.2), (5.40, 0.12, 3.5), (8.93, 0.05, 5.5)]
MARIMBA = [(1.0, 1.0, 1.0), (3.93, 0.32, 3.2), (9.2, 0.08, 7.0)]


def bell(f, dur=1.4, tau=0.55, shimmer=0.0012):
    return partials(f, dur, SOFT_BELL, tau, onset_ms=1.5, shimmer=shimmer)


def glock(f, dur=1.0, tau=0.38):
    return partials(f, dur, GLOCKEN, tau, onset_ms=0.8, shimmer=0.0009)


def marimba(f, dur=0.7, tau=0.22):
    s = partials(f, dur, MARIMBA, tau, onset_ms=1.2)
    # the mallet: a few ms of soft, low-passed noise
    rnd = random.Random(int(f))
    lp = 0.0
    for i in range(int(0.012 * RATE)):
        lp += 0.25 * (rnd.uniform(-1, 1) - lp)
        s[i] += 0.35 * lp * math.exp(-i / (0.003 * RATE)) * attack(i / RATE, 0.5)
    return s


def fm_bell(f, dur=1.6, tau=0.6, ratio=1.4, index=2.2, itau=0.35):
    """Chowning's FM bell: an inharmonic modulator whose index decays."""
    out = []
    for i in range(int(dur * RATE)):
        t = i / RATE
        idx = index * math.exp(-t / itau)
        m = math.sin(TAU * f * ratio * t)
        out.append(math.exp(-t / tau) * math.sin(TAU * f * t + idx * m) * attack(t, 1.0))
    return out


def epiano(f, dur=1.3, tau=0.5, index=1.6, itau=0.12):
    """An FM electric piano: 1:1 modulation that softens fast, a little
    tine an octave and a fifth up."""
    out = []
    for i in range(int(dur * RATE)):
        t = i / RATE
        idx = index * math.exp(-t / itau)
        body = math.sin(TAU * f * t + idx * math.sin(TAU * f * t))
        tine = 0.12 * math.exp(-t / 0.05) * math.sin(TAU * f * 3 * t)
        out.append(math.exp(-t / tau) * (body + tine) * attack(t, 1.5))
    return out


def pluck(f, dur=1.1, decay=0.996, seed=1):
    """Karplus-Strong plucked string, in tune: the loop's delay line, its
    two-point average (half a sample) and a first-order allpass (the
    fraction left) add up to exactly one period of `f`."""
    rnd = random.Random(seed)
    period = RATE / f
    n = max(2, int(period - 0.5))
    frac = period - 0.5 - n
    c = (1 - frac) / (1 + frac)  # allpass delaying `frac` samples
    burst = [rnd.uniform(-1, 1) for _ in range(n)]
    mean = sum(burst) / n
    burst = [v - mean for v in burst]  # no DC: it would never decay
    # soften the excitation (a finger, not a pick)
    for _ in range(4):
        burst = [(burst[i] + burst[i - 1]) * 0.5 for i in range(n)]
    y, ax, ay = [], 0.0, 0.0
    for i in range(int(dur * RATE)):
        if i < n:
            y.append(burst[i])
            continue
        x = decay * 0.5 * (y[i - n] + (y[i - n - 1] if i > n else 0.0))
        ay = c * x + ax - c * ay
        ax = x
        y.append(ay)
    return [v * attack(i / RATE, 0.6) for i, v in enumerate(y)]


def drop(f0, f1, dur=0.16, sweep=0.045, tau=0.04):
    """A water drop / bubble: a sine gliding up from f0 to f1."""
    out, phase = [], 0.0
    for i in range(int(dur * RATE)):
        t = i / RATE
        f = f1 - (f1 - f0) * math.exp(-t / (sweep / 3))
        phase += TAU * f / RATE
        out.append(math.exp(-t / tau) * math.sin(phase) * attack(t, 1.0))
    return out


def knock(f, dur=0.25):
    """A soft knock on wood: a damped low tone and a short thud."""
    s = partials(f, dur, [(1.0, 1.0, 1.0), (2.3, 0.4, 2.0), (4.1, 0.15, 3.0)], 0.035, onset_ms=0.6)
    rnd = random.Random(7)
    lp = 0.0
    for i in range(int(0.02 * RATE)):
        lp += 0.08 * (rnd.uniform(-1, 1) - lp)
        s[i] += 1.2 * lp * math.exp(-i / (0.006 * RATE)) * attack(i / RATE, 0.5)
    return s


# ----- mixing ------------------------------------------------------------------


class Mix:
    def __init__(self, seconds):
        self.s = [0.0] * int(seconds * RATE)

    def add(self, at, samples, gain=1.0, release=0.04):
        """`samples` from `at` seconds on; their last `release` seconds
        fade out (a voice cut off while it still rings would click)."""
        samples = list(samples)
        r = min(len(samples), int(release * RATE))
        for i in range(r):
            samples[len(samples) - r + i] *= 0.5 * (1 + math.cos(math.pi * (i + 1) / r))
        o = int(at * RATE)
        if o + len(samples) > len(self.s):
            self.s.extend([0.0] * (o + len(samples) - len(self.s)))
        for i, v in enumerate(samples):
            self.s[o + i] += gain * v
        return self


def dc_block(x, cutoff=30.0):
    """One-pole high-pass: no DC, no subsonic rumble."""
    a = math.exp(-TAU * cutoff / RATE)
    out, px, py = [], 0.0, 0.0
    for v in x:
        py = a * (py + v - px)
        px = v
        out.append(py)
    return out


def reverb(mono, wet=0.22, room=0.72, damp=0.35):
    """Freeverb (8 combs, 4 allpasses per side), stereo out."""
    scale = RATE / 44100
    combs = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617]
    allps = [556, 441, 341, 225]
    fb, d1 = room * 0.28 + 0.7, damp * 0.4
    sides = []
    for spread in (0, 23):
        acc = [0.0] * len(mono)
        for c in combs:
            size = int((c + spread) * scale)
            buf, idx, store = [0.0] * size, 0, 0.0
            for i, x in enumerate(mono):
                y = buf[idx]
                store = y * (1 - d1) + store * d1
                buf[idx] = x * 0.015 + store * fb
                idx = idx + 1 if idx + 1 < size else 0
                acc[i] += y
        for a in allps:
            size = int((a + spread) * scale)
            buf, idx = [0.0] * size, 0
            for i, x in enumerate(acc):
                b = buf[idx]
                buf[idx] = x + b * 0.5
                acc[i] = b - x
                idx = idx + 1 if idx + 1 < size else 0
        sides.append(acc)
    return [[d + wet * 3.0 * r for d, r in zip(mono, side)] for side in sides]


def finish(mix, wet=0.22, tail=0.12, rms_target=-17.0, peak_max=-1.0):
    """Reverb (`wet` of it), a fade at the end, level: the loudest 300 ms
    at `rms_target` dBFS, the peak at most `peak_max`."""
    mono = dc_block(mix.s + [0.0] * int((0.15 + wet) * RATE))
    left, right = reverb(mono, wet=wet)
    fade = int(tail * RATE)
    for i in range(fade):
        g = 0.5 * (1 + math.cos(math.pi * i / fade))
        left[-fade + i] *= g
        right[-fade + i] *= g
    win = int(0.3 * RATE)
    sq = [(l * l + r * r) / 2 for l, r in zip(left, right)]
    run, best = sum(sq[:win]), 0.0
    for i in range(win, len(sq)):
        best = max(best, run)
        run += sq[i] - sq[i - win]
    best = max(best, run)
    rms = math.sqrt(best / win) or 1e-9
    gain = 10 ** (rms_target / 20) / rms
    peak = max(max(abs(v) for v in left), max(abs(v) for v in right)) * gain
    if peak > 10 ** (peak_max / 20):
        gain *= 10 ** (peak_max / 20) / peak
    return [v * gain for v in left], [v * gain for v in right]


def write(path, stereo):
    left, right = stereo
    frames = bytearray()
    for l, r in zip(left, right):
        frames += struct.pack("<hh", int(max(-1, min(1, l)) * 32767), int(max(-1, min(1, r)) * 32767))
    with wave.open(path, "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(bytes(frames))


# ----- the sounds ----------------------------------------------------------------


def chime():
    """Two soft electric-piano notes a fifth apart, rising: done."""
    return Mix(1.4).add(0, epiano(hz(n("E5"))), 0.8).add(0.11, epiano(hz(n("B5"))), 0.75)


def ding():
    """One warm bell."""
    return Mix(1.6).add(0, bell(hz(n("A5")), dur=1.6, tau=0.6))


def glass():
    """A bright glass ping, an octave shimmering above it."""
    return Mix(1.1).add(0, glock(hz(n("E6")))).add(0.004, glock(hz(n("E7")), tau=0.2), 0.18)


def marimba_sound():
    """Two marimba notes, a fourth up."""
    return Mix(0.9).add(0, marimba(hz(n("G5")))).add(0.12, marimba(hz(n("C6"))), 0.9)


def harp():
    """A quick plucked arpeggio, C major 7th."""
    m = Mix(1.4)
    for i, note in enumerate(["C5", "E5", "G5", "B5", "C6"]):
        m.add(i * 0.065, pluck(hz(n(note)), seed=i + 1), 0.55)
    return m


def success():
    """A rising bell triad that rings out: a task well done."""
    m = Mix(1.8)
    for i, note in enumerate(["C5", "E5", "G5"]):
        m.add(i * 0.09, bell(hz(n(note)), dur=1.0, tau=0.35), 0.55)
    m.add(0.27, bell(hz(n("C6")), dur=1.5, tau=0.6), 0.7)
    return m


def bubble():
    """Two water drops."""
    return Mix(0.4).add(0, drop(700, 1500)).add(0.1, drop(900, 1900), 0.8)


def pop():
    """One soft pop."""
    return Mix(0.25).add(0, drop(420, 980, dur=0.12, sweep=0.03, tau=0.03))


def knock_sound():
    """Two soft knocks: someone's at the door."""
    return Mix(0.5).add(0, knock(185)).add(0.14, knock(185), 0.85)


def doorbell():
    """Ding-dong, a major third down: come and look."""
    return Mix(1.6).add(0, fm_bell(hz(n("E5")), dur=0.9, tau=0.5, ratio=2.0, index=1.2)).add(
        0.32, fm_bell(hz(n("C5")), dur=1.3, tau=0.6, ratio=2.0, index=1.2), 0.95
    )


def sparkle():
    """A fast, quiet run up a pentatonic scale."""
    m = Mix(1.2)
    for i, note in enumerate(["E6", "G6", "A6", "C7", "E7"]):
        m.add(i * 0.045, glock(hz(n(note)), dur=0.7, tau=0.22), 0.5 - 0.05 * i)
    return m


def error():
    """Two low notes falling a tritone, a little rough: it failed."""
    lo = Mix(1.3)
    for at, note in ((0, "E4"), (0.16, "Bb3")):
        f = hz(n(note))
        lo.add(at, fm_bell(f, dur=0.9, tau=0.32, ratio=1.0, index=2.6, itau=0.2), 0.7)
        lo.add(at, fm_bell(f * 1.006, dur=0.9, tau=0.32, ratio=1.0, index=2.6, itau=0.2), 0.35)
    return lo


# name: (the sound, how much reverb); the short percussive ones drier
SOUNDS = {
    "chime": (chime, 0.22),
    "ding": (ding, 0.22),
    "glass": (glass, 0.22),
    "marimba": (marimba_sound, 0.18),
    "harp": (harp, 0.2),
    "success": (success, 0.22),
    "bubble": (bubble, 0.08),
    "pop": (pop, 0.06),
    "knock": (knock_sound, 0.07),
    "doorbell": (doorbell, 0.2),
    "sparkle": (sparkle, 0.22),
    "error": (error, 0.16),
}


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    out = sys.argv[1]
    only = set(sys.argv[2:])
    unknown = only - SOUNDS.keys()
    if unknown:
        sys.exit(f"unknown sound(s): {', '.join(sorted(unknown))} (known: {', '.join(SOUNDS)})")
    os.makedirs(out, exist_ok=True)
    for name, (make, wet) in SOUNDS.items():
        if only and name not in only:
            continue
        write(os.path.join(out, f"{name}.wav"), finish(make(), wet=wet))
        print(name)


if __name__ == "__main__":
    main()
