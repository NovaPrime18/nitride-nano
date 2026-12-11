#!/usr/bin/env python3
"""Join a nitride-nano NVS dump to a 5.5-digit DMM CSV and fit the CV map.

The board's `NVS DUMP` (CFG menu -> NVS DUMP -> encoder) writes a CSV like:

    # nitride-nano run=3 mode=CAL profile=STAIR ... sample_ms=60 ...
    t_ms,seq,point,vset_mv,vout_ina_mv,...,cv_code,trim_lsb,die_temp_c,flags
    0,0,0,5000,4998,...,2343,0,31,129
    ...

This script aligns that trace to a DMM log, averages the DMM over each
staircase plateau, and least-squares fits

    V_DMM = A - B * cv_code

which is the map `board.rs` wants (`CV_CAL_A_MV` / `CV_CAL_B_UV_PER_LSB`). It
also reports the DMM/U12 scale `k` for `INA228_OUT_VBUS_SCALE_NUM/DEN`, the
on-board fit that the run itself stored (from the dump header), and the
residuals of both. The DMM is the reference, so this is the fit to trust
"before the servo": the servo should then have almost nothing left to trim.

Usage:
    python3 fit_dmm.py --board dump.csv --dmm dmm.csv
    python3 fit_dmm.py --board dump.csv --dmm dmm.csv --time-col time --volt-col V
    python3 fit_dmm.py --board dump.csv --dmm dmm.csv --offset-ms 12340 --json run3.json
    python3 fit_dmm.py --board dump.csv --dmm dmm.csv --joined joined.csv

DMM CSV notes:
  * comma, semicolon, tab or whitespace separated; a header row is optional;
  * time may be seconds, milliseconds, HH:MM:SS[.fff] or ISO-8601;
  * voltage may be V or mV, with or without a unit suffix; European decimal
    commas are accepted when the delimiter is not a comma;
  * if the column choice is ambiguous, pass --time-col/--volt-col by name or
    0-based index.

The alignment is found by matching the board's setpoint staircase/ramp to the
DMM trace (grid search, then refine), so the DMM's clock does not have to be
synchronised with the board. `--offset-ms` overrides it. For a staircase, the
DMM levels are matched to the board's point sequence in order (the absolute
offset does not matter) and each level is averaged over its middle.

The board input may be the full NVS dump or the bare CSV without the leading
`# nitride-nano ...` line; the mode/profile are then inferred from the record
flags and a warning is printed. The fit rejects points beyond 6*MAD by default
(a local controller bump is not something a linear A/B map can correct); pass
`--no-reject` to keep every point.
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import re
import sys
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

# Record flag bits, mirrored from firmware/src/nvs.rs.
F_INA_OK = 1 << 0
F_CC_ACTIVE = 1 << 1
F_SAGGING = 1 << 2
F_SERVO_MASK = 0b11 << 3
F_SERVO_SHIFT = 3
F_PERF = 1 << 5
F_DOWN = 1 << 6
F_POINT_VALID = 1 << 7
F_RAMP = 1 << 8
F_PREAMBLE = 1 << 9

COLUMNS = [
    "t_ms", "seq", "point", "vset_mv", "vout_ina_mv", "vout_adc_mv",
    "iout_ina_ma", "iout_adc_ma", "vin_mv", "iin_ma", "pin_mw", "pout_mw",
    "cv_code", "trim_lsb", "die_temp_c", "flags",
]


# ---------------------------------------------------------------------------
# Board dump
# ---------------------------------------------------------------------------

@dataclass
class BoardDump:
    header: dict = field(default_factory=dict)
    rows: list[dict] = field(default_factory=list)

    @property
    def mode(self) -> str:
        return str(self.header.get("mode", "?"))

    @property
    def profile(self) -> str:
        return str(self.header.get("profile", "?"))


def parse_header(line: str) -> dict:
    """Parse `# nitride-nano run=3 mode=CAL ...` into a dict."""
    text = line.lstrip("#").strip()
    if text.startswith("nitride-nano"):
        text = text[len("nitride-nano"):].strip()
    out = {}
    for tok in text.split():
        if "=" in tok:
            k, v = tok.split("=", 1)
            out[k] = v
    return out


def read_board(path: Path) -> BoardDump:
    dump = BoardDump()
    column_header = None
    with path.open("r", encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.rstrip("\r\n")
            if not line:
                continue
            if line.startswith("#"):
                if "nitride-nano" in line:
                    dump.header = parse_header(line)
                continue
            if column_header is None:
                fields = next(csv.reader([line]))
                fields = [x.strip() for x in fields]
                if fields and fields[0] == "t_ms":
                    column_header = fields
                    missing = [c for c in COLUMNS if c not in fields]
                    if missing:
                        sys.exit(f"error: board dump is missing columns: {missing}")
                    continue
                # A dump without the column header: assume firmware order.
                column_header = COLUMNS
            fields = next(csv.reader([line]))
            if len(fields) < len(column_header):
                continue
            row = {}
            try:
                for name, value in zip(column_header, fields):
                    row[name] = int(value)
            except ValueError:
                continue
            dump.rows.append(row)
    if not dump.rows:
        sys.exit("error: no data rows found")
    if not dump.header:
        # A bare CSV (for example a copy-paste that dropped the leading
        # `# nitride-nano ...` line). The columns are self-describing, so infer
        # what the report needs and say so loudly rather than refusing to run.
        flags_any = 0
        for r in dump.rows:
            flags_any |= r["flags"]
        profile = "RAMP" if (flags_any & F_RAMP) else "STAIR"
        mode = "PERF" if (flags_any & F_PERF) else "CAL"
        points = len({r["point"] for r in dump.rows}) if profile == "STAIR" else 0
        dump.header = {
            "run": "?",
            "mode": mode,
            "profile": profile,
            "samples": str(len(dump.rows)),
            "duration_ms": str(max(r["t_ms"] for r in dump.rows)),
            "points": str(points),
        }
        print(
            "warning: board dump has no '# nitride-nano ...' header; "
            f"inferred mode={mode} profile={profile} from the {len(dump.rows)} records"
        )
    return dump


# ---------------------------------------------------------------------------
# DMM CSV
# ---------------------------------------------------------------------------

@dataclass
class DmmTrace:
    times_s: list[float]
    volts_mv: list[float]
    path: Path

    def __len__(self) -> int:
        return len(self.times_s)


def _is_number(s: str) -> bool:
    try:
        float(s.strip())
        return True
    except ValueError:
        return False


def _is_value(s: str) -> bool:
    """Numeric after stripping a trailing V/mV/s/ms unit (not a bare time)."""
    t = s.strip().replace(" ", "").replace(",", ".")
    low = t.lower()
    for suffix in ("mv", "v", "ms", "s"):
        if low.endswith(suffix):
            t = t[: -len(suffix)]
            break
    try:
        float(t)
        return True
    except ValueError:
        return False


def _sniff_delimiter(lines: list[str]) -> str:
    counts = {",": 0, ";": 0, "\t": 0}
    for line in lines[:20]:
        for d in counts:
            counts[d] += line.count(d)
    best = max(counts, key=counts.get)
    if counts[best] == 0:
        return " "
    return best


def _split(line: str, delimiter: str) -> list[str]:
    if delimiter == " ":
        return re.split(r"\s+", line.strip())
    return next(csv.reader([line], delimiter=delimiter))


def _parse_time(text: str) -> float:
    s = text.strip()
    # Strip a trailing unit.
    m = re.match(r"^([-+]?[0-9.,]+)\s*(ms|s)?$", s, re.IGNORECASE)
    if m:
        value = float(m.group(1).replace(",", "."))
        if m.group(2) and m.group(2).lower() == "ms":
            value /= 1000.0
        return value
    if ":" in s:
        try:
            return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()
        except ValueError:
            pass
        parts = s.split(":")
        if len(parts) == 3:
            return float(parts[0]) * 3600 + float(parts[1]) * 60 + float(parts[2])
    raise ValueError(f"cannot parse time {text!r}")


def _parse_volt(text: str, unit: str) -> float:
    s = text.strip().replace(" ", "")
    low = s.lower()
    if low.endswith("mv"):
        return float(s[:-2].replace(",", "."))
    if low.endswith("v"):
        return float(s[:-1].replace(",", ".")) * 1000.0
    value = float(s.replace(",", "."))
    if unit == "V":
        return value * 1000.0
    if unit == "mV":
        return value
    # Auto: a bench DMM reading 5.5 digits will be < 200 in volts and >= 200
    # in millivolts over this board's 5..56 V range.
    return value * 1000.0 if abs(value) < 200.0 else value


def read_dmm(
    path: Path,
    time_col: str | None,
    volt_col: str | None,
    time_unit: str,
    volt_unit: str,
) -> DmmTrace:
    raw = [ln.strip() for ln in path.read_text(encoding="utf-8", errors="replace").splitlines()]
    raw = [ln for ln in raw if ln and not ln.startswith("#") and not ln.startswith("//")]
    if not raw:
        sys.exit(f"error: {path} has no data")
    delimiter = _sniff_delimiter(raw)

    # Find the data block: the longest run of lines with a value field. This
    # survives instrument exports that print model/serial/date preamble lines
    # (some of which contain a version number and would otherwise look like
    # data). The line immediately before the block is the header, if any.
    header = None
    data_start = 0
    best_start = 0
    best_len = 0
    i = 0
    while i < len(raw):
        fields = _split(raw[i], delimiter)
        if len(fields) >= 2 and any(_is_value(f) for f in fields):
            j = i
            while j < len(raw):
                fj = _split(raw[j], delimiter)
                if len(fj) < 2 or not any(_is_value(f) for f in fj):
                    break
                j += 1
            if j - i > best_len:
                best_start = i
                best_len = j - i
            i = j
        else:
            i += 1
    data_start = best_start
    if data_start > 0:
        prev = _split(raw[data_start - 1], delimiter)
        if len(prev) >= 2 and not any(_is_value(f) for f in prev):
            header = [p.strip() for p in prev]

    def pick(spec: str | None, needle: tuple[str, ...], fallback: int) -> int:
        if spec is None:
            if header:
                for idx, name in enumerate(header):
                    low = name.lower()
                    if any(n in low for n in needle):
                        return idx
            return fallback
        try:
            return int(spec)
        except ValueError:
            pass
        if header:
            for idx, name in enumerate(header):
                if spec.lower() in name.lower():
                    return idx
        sys.exit(f"error: column {spec!r} not found (header={header})")

    tcol = pick(time_col, ("time", "sec", "stamp", "date"), 0)
    vcol = pick(volt_col, ("volt", "reading", "value", "dcv", "vdc"), 1)
    # Some DMM exports (Brymen included) carry a per-row engineering unit; use
    # it when present so an auto-range switch from V to mV is not misread.
    ucol = None
    if header:
        for idx, name in enumerate(header):
            if "unit" in name.lower():
                ucol = idx
                break

    def row_unit(fields: list[str]) -> str:
        if ucol is None or ucol >= len(fields):
            return volt_unit
        u = fields[ucol].strip().lower()
        if "mv" in u:
            return "mV"
        if u.startswith("v") or "volt" in u:
            return "V"
        return volt_unit

    times: list[float] = []
    volts: list[float] = []
    for line in raw[data_start:]:
        fields = _split(line, delimiter)
        if len(fields) <= max(tcol, vcol):
            continue
        try:
            t = _parse_time(fields[tcol])
            v = _parse_volt(fields[vcol], row_unit(fields))
        except (ValueError, IndexError):
            continue
        times.append(t)
        volts.append(v)

    if len(times) < 4:
        sys.exit(f"error: only {len(times)} usable DMM samples; check --time-col/--volt-col")

    # Time unit heuristic for a plain numeric axis: a 0.1..1 s DMM cadence is
    # seconds; 50..1000 is milliseconds.
    deltas = [b - a for a, b in zip(times, times[1:]) if b > a]
    if deltas and time_unit == "auto":
        median = sorted(deltas)[len(deltas) // 2]
        if median > 5.0:
            times = [t / 1000.0 for t in times]

    order = sorted(range(len(times)), key=lambda i: times[i])
    times = [times[i] for i in order]
    volts = [volts[i] for i in order]
    return DmmTrace(times_s=times, volts_mv=volts, path=path)


# ---------------------------------------------------------------------------
# Alignment
# ---------------------------------------------------------------------------

def interp(ts: list[float], vs: list[float], t: float) -> float | None:
    """Linear interpolation, clamped at the ends."""
    if t <= ts[0]:
        return vs[0]
    if t >= ts[-1]:
        return vs[-1]
    lo, hi = 0, len(ts) - 1
    while hi - lo > 1:
        mid = (lo + hi) // 2
        if ts[mid] <= t:
            lo = mid
        else:
            hi = mid
    span = ts[hi] - ts[lo]
    if span <= 0:
        return vs[lo]
    f = (t - ts[lo]) / span
    return vs[lo] * (1.0 - f) + vs[hi] * f


def _series(board: BoardDump, step_s: float) -> tuple[list[float], list[float]]:
    """Board setpoint on a uniform time grid, in seconds from run start."""
    end_s = max(r["t_ms"] for r in board.rows) / 1000.0
    n = max(2, int(end_s / step_s) + 1)
    bt = [i * step_s for i in range(n)]
    bv = []
    j = 0
    for t in bt:
        while j + 1 < len(board.rows) and board.rows[j + 1]["t_ms"] / 1000.0 <= t:
            j += 1
        bv.append(float(board.rows[j]["vset_mv"]))
    return bt, bv


def find_offset_ms(board: BoardDump, dmm: DmmTrace, override: float | None) -> tuple[float, float]:
    """Return (offset_ms, score). `board_t = dmm_rel_t + offset`."""
    if override is not None:
        return override, float("nan")

    step = 0.2
    bt, bv = _series(board, step)
    t0 = dmm.times_s[0]
    dmm_rel = [t - t0 for t in dmm.times_s]
    span = dmm_rel[-1] if dmm_rel else 0.0
    run_s = bt[-1] if bt else 0.0

    def score(offset_s: float) -> float | None:
        total = 0.0
        n = 0
        for t, v in zip(bt, bv):
            dt = t - offset_s
            if dt < 0.0 or dt > span:
                continue
            dv = interp(dmm_rel, dmm.volts_mv, dt)
            diff = dv - v
            total += diff * diff
            n += 1
        if n < max(8, len(bt) // 3):
            return None
        return total / n

    # Coarse: 200 ms steps over the run plus the DMM's own pre/post-roll.
    lo = -run_s - 1.0
    hi = span + 1.0
    best: tuple[float, float] | None = None
    k = int((hi - lo) / step) + 1
    for i in range(k):
        o = lo + i * step
        s = score(o)
        if s is not None and (best is None or s < best[1]):
            best = (o, s)
    if best is None:
        return 0.0, float("nan")

    # Refine at 20 ms over ±0.25 s.
    o0 = best[0]
    for i in range(-12, 13):
        o = o0 + i * 0.02
        s = score(o)
        if s is not None and s < best[1]:
            best = (o, s)
    return best[0] * 1000.0, math.sqrt(best[1])


# ---------------------------------------------------------------------------
# Fits
# ---------------------------------------------------------------------------

@dataclass
class LineFit:
    a_mv: float
    b_uv: float
    points: int
    max_resid_mv: float
    mean_resid_mv: float
    rms_resid_mv: float
    r2: float


def affine_fit(pairs: list[tuple[float, float]]) -> LineFit:
    """OLS of V(mV) against code; returns A (mV at code 0), B (µV/code)."""
    n = len(pairs)
    if n < 3:
        sys.exit(f"error: only {n} points for the fit (need >= 3)")
    sx = sum(x for x, _ in pairs)
    sy = sum(y for _, y in pairs)
    sxx = sum(x * x for x, _ in pairs)
    sxy = sum(x * y for x, y in pairs)
    den = n * sxx - sx * sx
    if den == 0:
        sys.exit("error: all points share one DAC code")
    slope = (n * sxy - sx * sy) / den       # mV per code (negative)
    intercept = (sy - slope * sx) / n       # mV at code 0
    resid = [y - (intercept + slope * x) for x, y in pairs]
    mean_y = sy / n
    ss_tot = sum((y - mean_y) ** 2 for _, y in pairs)
    ss_res = sum(r * r for r in resid)
    return LineFit(
        a_mv=intercept,
        b_uv=-slope * 1000.0,
        points=n,
        max_resid_mv=max(abs(r) for r in resid),
        mean_resid_mv=sum(abs(r) for r in resid) / n,
        rms_resid_mv=math.sqrt(ss_res / n),
        r2=1.0 - ss_res / ss_tot if ss_tot else 1.0,
    )


def scale_fit(pairs: list[tuple[float, float]]) -> tuple[float, float, float]:
    """OLS V_dmm = k*V_u12 + c; returns (k, c_mv, rms_mv)."""
    n = len(pairs)
    sx = sum(x for x, _ in pairs)
    sy = sum(y for _, y in pairs)
    sxx = sum(x * x for x, _ in pairs)
    sxy = sum(x * y for x, y in pairs)
    den = n * sxx - sx * sx
    if den == 0:
        return 1.0, 0.0, 0.0
    k = (n * sxy - sx * sy) / den
    c = (sy - k * sx) / n
    rms = math.sqrt(sum((y - (k * x + c)) ** 2 for x, y in pairs) / n)
    return k, c, rms


def robust_affine_fit(
    pairs: list[tuple[float, float]], reject: bool = True
) -> tuple[LineFit, list[int], list[int]]:
    """OLS with a simple iterative outlier rejection.

    The bench data has a real disturbance at ~16 V (the 20 V input rail puts
    that output in the LT8390A's 4-switch band); one point there can pull a
    perfectly good line. Reject residuals beyond max(6·MAD, 80 mV), refit, and
    report what was dropped. The map is linear, so a local 200 mV bump is
    something the servo — not A/B — has to handle.
    """
    n = len(pairs)
    if n < 3:
        return affine_fit(pairs), list(range(n)), []
    idx = list(range(n))
    rejected: list[int] = []
    fit = affine_fit(pairs)
    if not reject:
        return fit, idx, rejected
    for _ in range(3):
        resid = [
            pairs[i][1] - (fit.a_mv + (-fit.b_uv / 1000.0) * pairs[i][0])
            for i in idx
        ]
        absr = sorted(abs(r) for r in resid)
        med = absr[len(absr) // 2] if absr else 0.0
        limit = max(6.0 * 1.4826 * med, 80.0)
        keep = [k for k, r in enumerate(resid) if abs(r) <= limit]
        if len(keep) == len(idx):
            break
        rejected.extend(idx[k] for k in range(len(idx)) if k not in keep)
        idx = [idx[k] for k in keep]
        if len(idx) < 3:
            break
        fit = affine_fit([pairs[i] for i in idx])
    return fit, idx, rejected


def rational(k: float, den: int = 10000) -> tuple[int, int]:
    num = round(k * den)
    g = math.gcd(num, den)
    return num // g, den // g


# ---------------------------------------------------------------------------
# Point extraction
# ---------------------------------------------------------------------------

@dataclass
class Point:
    point: int
    code: float
    vset_mv: float
    vout_ina_mv: float
    vout_adc_mv: float
    dmm_mv: float
    dmm_n: int
    up: bool
    valid: bool


def board_points(board: BoardDump) -> list[Point]:
    groups: dict[int, list[dict]] = {}
    for row in board.rows:
        groups.setdefault(int(row["point"]), []).append(row)
    out = []
    for point in sorted(groups):
        rows = groups[point]
        valid_rows = [
            r for r in rows
            if (r["flags"] & F_INA_OK)
            and (r["flags"] & F_POINT_VALID)
            and not (r["flags"] & (F_CC_ACTIVE | F_SAGGING))
            and r["vout_ina_mv"] > 1000
        ]
        base = valid_rows if valid_rows else rows
        n = len(base)
        out.append(Point(
            point=point,
            code=sum(r["cv_code"] for r in base) / n,
            vset_mv=sum(r["vset_mv"] for r in base) / n,
            vout_ina_mv=sum(r["vout_ina_mv"] for r in base) / n,
            vout_adc_mv=sum(r["vout_adc_mv"] for r in base) / n,
            dmm_mv=float("nan"),
            dmm_n=0,
            up=not (rows[0]["flags"] & F_DOWN),
            valid=bool(valid_rows),
        ))
    return out


@dataclass
class Plateau:
    mean_mv: float
    samples: int
    level: int


def detect_plateaus(
    trace: DmmTrace, threshold_mv: float = 400.0, min_samples: int = 3
) -> list[Plateau]:
    """Split the DMM trace into settled levels by a step threshold.

    The board in the first bench run is ~0.64 V above its setpoint, so a level
    rounding to the nearest volt would label the 5 V point as 6 V and shift the
    whole match. Detect stable levels by a threshold instead: any change larger
    than half a 1 V step starts a new group, and groups shorter than a few
    samples are the transition/lag and are dropped. The matching below assigns
    the levels to the board's point sequence in order, so the absolute offset
    (and any gain error) is irrelevant to the match; it is what the fit
    measures.
    """
    if not trace.volts_mv:
        return []
    groups: list[list[float]] = []
    cur = [trace.volts_mv[0]]
    for v in trace.volts_mv[1:]:
        mean = sum(cur) / len(cur)
        if abs(v - mean) > threshold_mv:
            groups.append(cur)
            cur = [v]
        else:
            cur.append(v)
    groups.append(cur)

    out: list[Plateau] = []
    for g in groups:
        if len(g) < min_samples:
            continue
        k = max(1, int(len(g) * 0.2))
        mid = g[k:len(g) - k] or g
        out.append(Plateau(mean_mv=sum(mid) / len(mid), samples=len(g), level=0))
    return out


def attach_dmm_plateaus(points: list[Point], trace: DmmTrace) -> int:
    """Match DMM plateaus to board points in order, with no clock alignment.

    The staircase's first level is the 5 V preamble; the pre-run 0 V level is
    far below it, so the first long level above 4 V is point 0. From there the
    levels are consumed in order. The 56 V turnaround is one physical level for
    two board points, so the second point reuses it.
    """
    plates = detect_plateaus(trace)
    if not plates:
        return 0
    start = next(
        (i for i, p in enumerate(plates) if p.mean_mv > 4000.0 and p.samples >= 4),
        None,
    )
    if start is None:
        return 0
    pi = start
    matched = 0
    last_vset = None
    last_plateau = None
    for p in points:
        if last_vset is not None and abs(p.vset_mv - last_vset) < 100.0:
            # Same setpoint as the previous point (the 56 V turnaround). The
            # converter holds 56 V for both points, so usually one plateau;
            # consume a second one only if the DMM split it.
            if (
                pi < len(plates)
                and last_plateau is not None
                and abs(plates[pi].mean_mv - last_plateau.mean_mv) <= 300.0
            ):
                last_plateau = plates[pi]
                pi += 1
            if last_plateau is not None:
                p.dmm_mv = last_plateau.mean_mv
                p.dmm_n = last_plateau.samples
                matched += 1
            continue
        if pi >= len(plates):
            break
        if last_plateau is not None and last_vset is not None:
            # Predict from the previous plateau and the setpoint step. Prefer
            # the very next plateau; only look one or two ahead when that
            # plateau is implausible (a DMM auto-range glitch or a dropped
            # level). Choosing the globally closest plateau is wrong near the
            # 56 V turnaround: the descending 55 V plateau is closer to the
            # predicted ascending 55 V than the ascending one is.
            pred = last_plateau.mean_mv + (p.vset_mv - last_vset)
            best = pi
            if abs(plates[pi].mean_mv - pred) > 500.0:
                window = list(range(pi + 1, min(pi + 3, len(plates))))
                if window:
                    cand = min(window, key=lambda j: abs(plates[j].mean_mv - pred))
                    if abs(plates[cand].mean_mv - pred) < abs(plates[pi].mean_mv - pred):
                        best = cand
            pi = best
        chosen = plates[pi]
        p.dmm_mv = chosen.mean_mv
        p.dmm_n = chosen.samples
        last_plateau = chosen
        last_vset = p.vset_mv
        pi += 1
        matched += 1
    return matched


def attach_dmm_points(
    board: BoardDump,
    points: list[Point],
    dmm: DmmTrace,
    offset_ms: float,
    settle_ms: float,
    keep_fraction: float,
) -> None:
    """Average the DMM over the middle of each staircase plateau."""
    rows_by_point: dict[int, list[dict]] = {}
    for row in board.rows:
        rows_by_point.setdefault(int(row["point"]), []).append(row)
    t0 = dmm.times_s[0]
    dmm_rel = [t - t0 for t in dmm.times_s]

    for p in points:
        rows = rows_by_point.get(p.point, [])
        if not rows:
            continue
        # The dump's rows for a point are its measurement window.
        start_ms = min(r["t_ms"] for r in rows)
        end_ms = max(r["t_ms"] for r in rows)
        span = max(1.0, end_ms - start_ms)
        skip = min(settle_ms, span * (1.0 - keep_fraction))
        lo_ms = start_ms + skip
        hi_ms = end_ms
        lo = (lo_ms - offset_ms) / 1000.0
        hi = (hi_ms - offset_ms) / 1000.0
        vals = [
            v for t, v in zip(dmm_rel, dmm.volts_mv)
            if lo <= t <= hi
        ]
        if not vals:
            # Fall back to the single nearest DMM sample.
            mid = ((lo + hi) * 0.5)
            nearest = min(range(len(dmm_rel)), key=lambda i: abs(dmm_rel[i] - mid))
            vals = [dmm.volts_mv[nearest]]
        p.dmm_mv = sum(vals) / len(vals)
        p.dmm_n = len(vals)


def attach_dmm_ramp(
    board: BoardDump,
    dmm: DmmTrace,
    offset_ms: float,
) -> tuple[list[tuple[float, float]], float, float]:
    """Return (code, V_dmm) pairs, and the DMM-vs-U12 RMS / DMM-vs-setpoint RMS."""
    t0 = dmm.times_s[0]
    dmm_rel = [t - t0 for t in dmm.times_s]
    board_t = [r["t_ms"] / 1000.0 for r in board.rows]
    codes = [float(r["cv_code"]) for r in board.rows]
    u12 = [float(r["vout_ina_mv"]) for r in board.rows]

    pairs: list[tuple[float, float]] = []
    err_u12 = 0.0
    err_set = 0.0
    n = 0
    for t, v in zip(dmm_rel, dmm.volts_mv):
        bt = t + offset_ms / 1000.0
        if bt < board_t[0] or bt > board_t[-1]:
            continue
        code = interp(board_t, codes, bt)
        u = interp(board_t, u12, bt)
        vs = interp(board_t, [float(r["vset_mv"]) for r in board.rows], bt)
        if code is None or u is None or vs is None:
            continue
        pairs.append((code, v))
        err_u12 += (v - u) ** 2
        err_set += (v - vs) ** 2
        n += 1
    if n == 0:
        sys.exit("error: no overlapping ramp samples after alignment; check --offset-ms")
    return pairs, math.sqrt(err_u12 / n), math.sqrt(err_set / n)


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

def fmt_fit(label: str, fit: LineFit) -> str:
    return (
        f"{label}: A={fit.a_mv:,.0f} mV  B={fit.b_uv:,.0f} uV/LSB  "
        f"points={fit.points}  max|r|={fit.max_resid_mv:.1f} mV  "
        f"rms={fit.rms_resid_mv:.1f} mV  R^2={fit.r2:.6f}"
    )


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--board", required=True, type=Path, help="NVS dump CSV from USB")
    ap.add_argument("--dmm", required=True, type=Path, help="DMM CSV")
    ap.add_argument("--time-col", default=None, help="DMM time column name or index")
    ap.add_argument("--volt-col", default=None, help="DMM voltage column name or index")
    ap.add_argument("--time-unit", choices=("auto", "s", "ms"), default="auto")
    ap.add_argument("--volt-unit", choices=("auto", "V", "mV"), default="auto")
    ap.add_argument("--offset-ms", type=float, default=None,
                    help="board_t = dmm_rel_t + offset; forces time alignment")
    ap.add_argument("--align", choices=("auto", "time", "plates"), default="auto",
                    help="staircase: plateau order (default) or time correlation")
    ap.add_argument("--dmm-settle-ms", type=float, default=250.0,
                    help="skip this much at the start of each point's window")
    ap.add_argument("--keep-fraction", type=float, default=0.75,
                    help="fraction of each point's window used for the DMM average")
    ap.add_argument("--all-points", action="store_true",
                    help="fit both directions (default: ascending only)")
    ap.add_argument("--no-reject", action="store_true",
                    help="keep every valid point in the fit (default: reject >6*MAD outliers)")
    ap.add_argument("--json", type=Path, default=None, help="write a JSON summary")
    ap.add_argument("--joined", type=Path, default=None, help="write the joined per-point CSV")
    args = ap.parse_args()

    board = read_board(args.board)
    dmm = read_dmm(args.dmm, args.time_col, args.volt_col, args.time_unit, args.volt_unit)
    is_stair = board.profile.upper().startswith("STAIR")
    use_plates = (
        is_stair
        and args.offset_ms is None
        and args.align in ("auto", "plates")
    )
    offset_ms, align_score = find_offset_ms(board, dmm, args.offset_ms)
    plateaus = 0

    print(f"board: run={board.header.get('run')} mode={board.mode} profile={board.profile} "
          f"samples={board.header.get('samples')} duration={board.header.get('duration_ms')} ms")
    print(f"dmm:   {args.dmm}  {len(dmm)} samples over {dmm.times_s[-1]-dmm.times_s[0]:.1f} s")
    if board.mode.upper() == "PERF":
        print("warning: PERF has the servo active; the DMM fit below is the closed-loop")
        print("         result, not the open-loop map. Run CAL STAIRCASE to fit A/B.")
    if use_plates:
        print("alignment: plateau order (no clock sync needed)")
    elif math.isnan(align_score):
        print(f"alignment: {offset_ms:.0f} ms (manual)")
    else:
        print(f"alignment: {offset_ms:.0f} ms (setpoint RMS {align_score:.1f} mV)")

    per_point: list[dict] = []
    dmm_fit: LineFit | None = None
    scale = (1.0, 0.0, 0.0)
    ramp_pairs: list[tuple[float, float]] = []

    if is_stair:
        points = board_points(board)
        if use_plates:
            plateaus = attach_dmm_plateaus(points, dmm)
            if plateaus < len(points) // 2:
                # Fall back to the time join if the DMM trace did not look like
                # a staircase (e.g. a slow logger that missed the dwells).
                print(f"plateau match only {plateaus}/{len(points)}; falling back to time alignment")
                use_plates = False
        if not use_plates:
            attach_dmm_points(board, points, dmm, offset_ms, args.dmm_settle_ms, args.keep_fraction)
        use = [p for p in points if p.valid and p.dmm_n > 0 and (args.all_points or p.up)]
        if not use:
            sys.exit("error: no valid points with DMM data (check alignment/valid flags)")
        pairs = [(p.code, p.dmm_mv) for p in use]
        dmm_fit, kept_idx, rejected = robust_affine_fit(pairs, not args.no_reject)
        kept_use = [use[i] for i in kept_idx]
        kept_points = {p.point for p in kept_use}
        scale = scale_fit([(p.vout_ina_mv, p.dmm_mv) for p in kept_use])
        per_point = [
            {
                "point": p.point,
                "up": p.up,
                "valid": p.valid,
                "code": round(p.code, 2),
                "vset_mv": p.vset_mv,
                "vout_ina_mv": p.vout_ina_mv,
                "vout_adc_mv": p.vout_adc_mv,
                "dmm_mv": round(p.dmm_mv, 2),
                "dmm_n": p.dmm_n,
                "dmm_minus_u12_mv": round(p.dmm_mv - p.vout_ina_mv, 2) if not math.isnan(p.dmm_mv) else None,
                "fit_kept": p.point in kept_points,
            }
            for p in points
        ]
        print()
        print(fmt_fit("DMM fit", dmm_fit))
        print(f"  DMM/U12 scale k={scale[0]:.6f}  offset={scale[1]:.2f} mV  rms={scale[2]:.2f} mV")
        print(f"  points used: {len(kept_use)} of {len(use)} fit points "
              f"({'both directions' if args.all_points else 'ascending only'})")
        if rejected:
            desc = []
            for i in rejected:
                p = use[i]
                pred = dmm_fit.a_mv + (-dmm_fit.b_uv / 1000.0) * p.code
                desc.append(f"{p.point} ({p.vset_mv/1000:.0f} V, {p.dmm_mv-pred:+.0f} mV)")
            print(f"  rejected {len(rejected)} outlier(s): " + ", ".join(desc))
            print("  (a linear A/B map cannot correct a local bump; the servo has to)")
        if use_plates:
            print(f"  matched {plateaus} DMM plateau(s) to {len(points)} board points")
    else:
        ramp_pairs, rms_u12, rms_set = attach_dmm_ramp(board, dmm, offset_ms)
        dmm_fit = affine_fit(ramp_pairs)
        print()
        print(fmt_fit("DMM ramp fit", dmm_fit))
        print(f"  DMM vs U12: rms={rms_u12:.1f} mV;  DMM vs setpoint: rms={rms_set:.1f} mV")
        print("  (a ramp is not settled, so use the staircase fit for the map)")

    hdr = board.header
    if hdr.get("fit_points") and int(hdr.get("fit_points", "0")) > 0:
        print()
        print(f"on-board fit (U12): A={int(hdr['fit_a_mv']):,} mV  B={int(hdr['fit_b_uv']):,} uV/LSB  "
              f"points={hdr['fit_points']}  max|r|={hdr.get('fit_max_resid_mv')} mV")
        if dmm_fit is not None:
            da = dmm_fit.a_mv - int(hdr["fit_a_mv"])
            db = dmm_fit.b_uv - int(hdr["fit_b_uv"])
            print(f"  delta vs DMM: dA={da:+.0f} mV  dB={db:+.0f} uV/LSB")

    num, den = rational(scale[0])
    is_stair = board.profile.upper().startswith("STAIR")
    print()
    print("Paste into src/board.rs (set CV_CAL_VALID = true):")
    print()
    print("pub const CV_CAL_VALID: bool = true;")
    if is_stair and dmm_fit is not None:
        print(f"pub const CV_CAL_A_MV: u32 = {round(dmm_fit.a_mv):_};")
        print(f"pub const CV_CAL_B_UV_PER_LSB: u32 = {round(dmm_fit.b_uv):_};")
        print(f"pub const INA228_OUT_VBUS_SCALE_NUM: u32 = {num};")
        print(f"pub const INA228_OUT_VBUS_SCALE_DEN: u32 = {den};")
    else:
        print("// (ramp: the DMM curve is not a settled map; run CAL STAIRCASE for A/B)")
    print()
    print("Verification (DMM fit, before the servo):")
    if is_stair and dmm_fit is not None:
        for vset in (5_000, 12_000, 20_000, 30_000, 48_000, 56_000):
            code = round((dmm_fit.a_mv - vset) * 1000.0 / dmm_fit.b_uv)
            vout = dmm_fit.a_mv - dmm_fit.b_uv * code / 1000.0
            print(f"  set {vset/1000:5.1f} V -> code {code:4d} -> {vout/1000:6.3f} V "
                  f"(1 LSB = {dmm_fit.b_uv/1000:.1f} mV)")

    if args.json:
        payload = {
            "board": str(args.board),
            "dmm": str(args.dmm),
            "header": board.header,
            "alignment_ms": None if use_plates else offset_ms,
            "alignment_rms_mv": None if (use_plates or math.isnan(align_score)) else align_score,
            "alignment": "plates" if use_plates else "time",
            "fit": None if dmm_fit is None else {
                "a_mv": dmm_fit.a_mv,
                "b_uv_per_lsb": dmm_fit.b_uv,
                "points": dmm_fit.points,
                "max_resid_mv": dmm_fit.max_resid_mv,
                "mean_resid_mv": dmm_fit.mean_resid_mv,
                "rms_resid_mv": dmm_fit.rms_resid_mv,
                "r2": dmm_fit.r2,
            },
            "dmm_vs_u12": None if not is_stair else {
                "scale": scale[0], "offset_mv": scale[1], "rms_mv": scale[2]
            },
            "rejected_points": None if not is_stair else [
                {"point": use[i].point, "vset_mv": use[i].vset_mv,
                 "dmm_mv": use[i].dmm_mv, "code": use[i].code}
                for i in rejected
            ],
            "board_fit": {
                "a_mv": hdr.get("fit_a_mv"),
                "b_uv_per_lsb": hdr.get("fit_b_uv"),
                "points": hdr.get("fit_points"),
            },
            "per_point": per_point,
        }
        args.json.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        print(f"\nJSON summary: {args.json}")

    if args.joined:
        with args.joined.open("w", newline="", encoding="utf-8") as f:
            w = csv.DictWriter(f, fieldnames=list(per_point[0].keys()) if per_point else ["code"])
            w.writeheader()
            for row in per_point:
                w.writerow(row)
        print(f"joined CSV: {args.joined}")


if __name__ == "__main__":
    main()
