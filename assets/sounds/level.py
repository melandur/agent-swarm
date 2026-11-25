#!/usr/bin/env python3
"""The gain (in dB) that brings a sound to the bundled sounds' level, by
generate.py's rule (`finish`): the loudest 300 ms at -17 dBFS RMS, the peak
at most -1 dBFS.

    ffmpeg -i IN -f f32le -ar 48000 - | python3 -I level.py CHANNELS

reads interleaved float32 (48 kHz, CHANNELS channels, default 2) on
stdin, prints the gain. Measure a file in its own channels: a mono one
plays at full level on both speakers, while ffmpeg's `-ac 2` upmix would
take 3 dB off it. Standard library only.
"""

import math
import sys
from array import array

RATE = 48000
RMS_TARGET = -17.0
PEAK_MAX = -1.0


def main():
    ch = int(sys.argv[1]) if len(sys.argv) > 1 else 2
    raw = sys.stdin.buffer.read()
    samples = array("f")
    samples.frombytes(raw[: len(raw) - len(raw) % (4 * ch)])
    if sys.byteorder != "little":
        samples.byteswap()
    if not samples:
        sys.exit("level.py: no audio on stdin")
    win = int(0.3 * RATE)
    # the mean square over the channels, per frame
    sq = [sum(v * v for v in samples[i : i + ch]) / ch for i in range(0, len(samples), ch)]
    run, best = sum(sq[:win]), 0.0
    for i in range(win, len(sq)):
        best = max(best, run)
        run += sq[i] - sq[i - win]
    best = max(best, run)
    rms = math.sqrt(best / win) or 1e-9
    gain = 10 ** (RMS_TARGET / 20) / rms
    peak = max(abs(v) for v in samples) * gain
    if peak > 10 ** (PEAK_MAX / 20):
        gain *= 10 ** (PEAK_MAX / 20) / peak
    print(f"{20 * math.log10(gain):.2f}")


if __name__ == "__main__":
    main()
