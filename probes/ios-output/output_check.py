"""Offline oracle for generated RemoteIO buffers. No audio session or file I/O."""
import math
import struct
from dataclasses import dataclass

FRAME = struct.Struct("=ff")
LIMIT = 65536
SCALE = 1 << 25


def require(ok, message):
    if not ok:
        raise ValueError(message)


def integer(x, low, high):
    return type(x) is int and low <= x <= high


def marker(epoch, position):
    """Exactly representable binary32, nonzero, <= 1/8 per channel."""
    require(integer(epoch, 1, 64) and integer(position, 0, LIMIT - 1), "marker bounds")
    base = (epoch - 1) * LIMIT
    return FRAME.pack((base + position + 1) / SCALE, -(base + LIMIT - position) / SCALE)


@dataclass(frozen=True)
class Counts:
    calls: int
    refused: int
    frames: int


class Check:
    """One instance per run. Feed complete valid-layout buffers after capture."""
    def __init__(self, epoch, total, maximum, source_rate, granted_rate):
        require(integer(epoch, 1, 64) and integer(total, 1, LIMIT), "source bounds")
        require(integer(maximum, 1, LIMIT), "slice maximum")
        require(all(type(x) in (float, int) and math.isfinite(x) and x > 0
                    for x in (source_rate, granted_rate)) and source_rate == granted_rate,
                "rate mismatch")
        self.epoch, self.total, self.maximum = epoch, total, maximum
        self.position = self.requested = self.calls = self.refused = 0
        self.closed = False

    def observe(self, epoch, requested, accepted, pcm):
        require(type(epoch) is int and epoch == self.epoch, "wrong epoch")
        require(integer(requested, 0, self.maximum), "invalid request")
        require(type(accepted) is bool and accepted == (not self.closed), "admission")
        require(isinstance(pcm, bytes) and len(pcm) == FRAME.size * requested, "byte count")
        used = min(requested, self.total - self.position) if accepted else 0
        for i in range(used):
            pos = self.position + i
            left, right = FRAME.unpack_from(pcm, i * FRAME.size)
            base = (epoch - 1) * LIMIT
            require(left * SCALE == base + pos + 1 and -right * SCALE == base + LIMIT - pos,
                    f"marker mismatch at epoch {epoch}, frame {pos}")
        require(not any(pcm[used * FRAME.size:]), "nonzero padding or late data")
        self.calls += 1
        self.refused += int(not accepted)
        self.requested += requested if accepted else 0
        self.position += used

    def stop(self):
        self.closed = True

    def finish(self, observed, complete=True):
        require(self.closed, "still open")
        require(observed == Counts(self.calls, self.refused, self.requested), "counter mismatch")
        require(self.position == min(self.requested, self.total), "cursor mismatch")
        require(not complete or self.position == self.total, "truncated playback")
        return self.requested - self.position
