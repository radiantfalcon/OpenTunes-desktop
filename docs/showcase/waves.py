"""Generate a looping indexed texture directly in page coordinates."""

from math import sin, cos, tau
from functools import lru_cache

FRAMES = 72
COLORS = [(9, 9, 9), (29, 29, 30), (74, 74, 77), (148, 148, 153), (241, 241, 243)]


@lru_cache
def palette():
    result = bytearray()
    for i in range(32):
        level = i * (len(COLORS) - 1) / 31
        j = min(int(level), len(COLORS) - 2)
        for a, b in zip(COLORS[j], COLORS[j + 1]):
            result.append(round(a + (b - a) * (level - j)))
    return bytes(result)


def field(left, top, cols, rows, viewport):
    """Move two crossing wave fronts in a circle through a warped grid.

    Each SVG has its own playback clock. Ease displacement to zero on cuts
    so neighboring images meet even if one is paused or loads late.
    """
    cells = []
    for y in range(rows):
        v = (top + y) / 12
        for x in range(cols):
            u = (left + x - viewport / 12) / 12
            edge = min(y, rows - y - 1)
            if left > 0:
                edge = min(edge, x)
            if (left + cols) * 6 < viewport:
                edge = min(edge, cols - x - 1)
            t = min(1, edge / max(2, min(10, rows // 2, cols // 2)))
            motion = t * t * (3 - 2 * t)
            bend = u + 0.87 * sin(0.9 * v - 0.4 * u)
            phase = (
                1.54 * bend
                + 0.76 * v
                + 1.28 * cos(0.64 * u + 0.38 * v)
                + 0.5 * sin(1.4 * v)
            )
            angle = 0.54 * v - 0.68 * u + 0.55 * sin(u + 0.72 * v)
            glow = 0.99 + 0.19 * cos(0.72 * u + 0.47 * v)
            cells.append((phase, motion * cos(angle), motion * sin(angle), glow))

    # A soft shoulder around each ridge, plus a thin second band of light.
    ramp = []
    for i in range(512):
        a = tau * i / 512
        light = (0.5 + 0.5 * cos(a)) ** 2 + 0.33 * (0.5 + 0.5 * cos(a * 2 - 2.1)) ** 7
        ramp.append(29 * light)
    for frame in range(FRAMES):
        angle = tau * frame / FRAMES
        dx, dy = cos(angle) * 1.35, sin(angle) * 1.35
        yield bytes(
            min(31, int(g * ramp[int((p + dx * a + dy * b) * 512 / tau) & 511]))
            for p, a, b, g in cells
        )
