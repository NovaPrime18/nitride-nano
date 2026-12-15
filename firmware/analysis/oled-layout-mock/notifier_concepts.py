"""Render concepts for the "V-set is inside the LT8390A 4-switch band" notifier.

The power screen is drawn from the same constants and primitives as the shipped
firmware: `font.py` parses the real 5x7 glyphs and mirrors the framebuffer
primitives, and the row/column constants are read out of `ssd1306_ui.rs`.  A
tile here is what the panel would show, pixel for pixel.

    python3 notifier_concepts.py

Writes `notifier_options.png` (whole comparison sheet) plus one PNG per
concept.  Nothing in this file is part of the firmware build.

The firmware ships concept 2 (`notifier_invert.png`): the Vout value, or the SET
value while it is editable, inverts for half of a 1 Hz cycle. The other tiles
are kept as the design record.
"""
import re
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

from font import Panel

HERE = Path(__file__).resolve().parent
SRC = HERE.parents[1] / "src/drivers/ssd1306_ui.rs"

W, H = 128, 64
FONT_W = 6
SCALE = 4

# ── layout constants, read from the shipped source ───────────────────────────

_text = SRC.read_text()
C = {}
for _m in re.finditer(r"const (\w+): u8 = ([^;]+);", _text):
    try:
        C[_m.group(1)] = int(eval(_m.group(2).strip(), {"__builtins__": {}}, dict(C)))
    except Exception:
        pass  # depends on a board:: constant, not on geometry

ROW_DIVIDER = C["ROW_DIVIDER"]
ROW_HEADER = C["ROW_HEADER"]
ROW_IN_VALUES = C["ROW_IN_VALUES"]
ROW_IN_BARS = C["ROW_IN_BARS"]
ROW_OUT_LABELS = C["ROW_OUT_LABELS"]
ROW_OUT_VALUES = C["ROW_OUT_VALUES"]
ROW_OUT_BARS = C["ROW_OUT_BARS"]
ROW_POWER_BAR = C["ROW_POWER_BAR"]
ROW_STATUS = C["ROW_STATUS"]
BAR_BOT = C["BAR_OFFSET_BOT"]

COL_IN_VALUE_RIGHT = C["COL_IN_VALUE_RIGHT"]
COL_IN2_LABEL = C["COL_IN2_LABEL"]
COL_IN2_VALUE_RIGHT = C["COL_IN2_VALUE_RIGHT"]
IN_VALUE_CLEAR_X = C["IN_VALUE_CLEAR_X"]
IN_VALUE_CLEAR_W = C["IN_VALUE_CLEAR_W"]
IN2_VALUE_CLEAR_X = C["IN2_VALUE_CLEAR_X"]
IN2_VALUE_CLEAR_W = C["IN2_VALUE_CLEAR_W"]
IN_BAR0_LEFT, IN_BAR0_RIGHT = C["IN_BAR0_LEFT"], C["IN_BAR0_RIGHT"]
IN_BAR1_LEFT, IN_BAR1_RIGHT = C["IN_BAR1_LEFT"], C["IN_BAR1_RIGHT"]

OUT_COL = [(0, 42), (43, 85), (86, 128)]      # value right edges
OUT_BARS = [(0, 41), (43, 84), (86, 127)]     # bar left/right
COL_EFF_RIGHT = C["COL_EFF_RIGHT"]
EFF_BAR_LEFT = C["EFF_BAR_LEFT"]
EFF_BAR_RIGHT = C["EFF_BAR_RIGHT"]

VIN_MAX_MV = 69_600
VOUT_MAX_MV = 60_000
IOUT_MAX_MA = 20_000
POWER_MAX_MW = 240_000

# ── 4-switch band ────────────────────────────────────────────────────────────
# The firmware's notifier test is the rail chooser's "unclean" window:
#
#   0.70 < VIN/VSET < 1.35     (board::AUTO_TRACK_BOOST_MAX_RATIO_PCT /
#                               board::AUTO_TRACK_BUCK_MIN_RATIO_PCT)
#
# i.e. the datasheet *exit* thresholds (typ 1.33 / 0.75, hard ends 1.35 / 0.73,
# guarded to 0.70), not the 1.25 / 0.85 entry thresholds.  The part is hysteretic, and a worst-case
# part only leaves at 1.35 / 0.70; bench data at 40 V -> 30 V (1.333) still
# shows the extra switching loss, which is why the wider window is the honest
# one.  Same constants as Auto-tracking, so the panel cannot disagree with it.
BAND_LO = 0.70
BAND_HI = 1.35


def in_band(vin_mv, vset_mv):
    """Mirror of `auto_track::in_four_switch_band` (strict at both edges)."""
    if vin_mv <= 0 or vset_mv <= 0:
        return False
    return BAND_LO < vin_mv / vset_mv < BAND_HI


# ── formatting (mirrors ssd1306_ui.rs) ───────────────────────────────────────

def fmt_value(milli):
    milli = min(int(milli), 9_999_999)
    if milli < 100_000:
        return f"{milli // 1000}.{milli % 1000:03d}"
    if milli < 1_000_000:
        return f"{milli // 1000}.{(milli % 1000) // 10:02d}"
    return f"{milli // 1000}.{(milli % 1000) // 100}"


def fmt_decimal_1(milli):
    milli = min(int(milli), 9_999_999)
    return f"{milli // 1000}.{(milli % 1000) // 100}"


def fmt_eff(pin_mw, pout_mw):
    if pin_mw <= 0:
        return "--%"
    e = pout_mw * 100.0 / pin_mw
    if e > 99.95:
        return ">100%"
    return f"{e:.1f}%"


# ── primitives ───────────────────────────────────────────────────────────────

def fill_on(p, x, y, w, h):
    for px in range(x, min(x + w, W)):
        for py in range(y, min(y + h, H)):
            p.set_pixel(px, py, True)


def bar(p, left, right, y, value, vmax):
    top, bot = y + 1, y + BAR_BOT
    p.draw_line(left, top, right, top)
    p.draw_line(left, bot, right, bot)
    p.draw_line(left, top, left, bot)
    p.draw_line(right, top, right, bot)
    inner_w = right - left - 1
    p.fill_rect(left + 1, top + 1, inner_w, bot - top - 1)
    frac = max(0.0, min(1.0, value / vmax))
    w = int(frac * inner_w)
    if w > 0:
        for row in range(top + 1, bot):
            p.draw_line(left + 1, row, left + w, row)


def rj(p, y, right, s):
    p.draw_str(right - len(s) * FONT_W, y, s)


# ── screen blocks ────────────────────────────────────────────────────────────

def header(p, a):
    p.fill_rect(0, 0, W, ROW_DIVIDER)
    p.draw_str(0, ROW_HEADER, "Fine" if a["vset_screen"] else a["temps"])
    p.draw_str(92, ROW_HEADER, "CV")
    p.draw_str(110, ROW_HEADER, "ON")
    p.draw_line(0, ROW_DIVIDER, W - 1, ROW_DIVIDER)


def input_block(p, a):
    p.draw_str(0, ROW_IN_VALUES, "Vin")
    p.fill_rect(IN_VALUE_CLEAR_X, ROW_IN_VALUES, IN_VALUE_CLEAR_W, 8)
    v = fmt_value(a["vin"])
    p.draw_str(COL_IN_VALUE_RIGHT - len(v) * FONT_W, ROW_IN_VALUES, v)
    p.draw_str(COL_IN_VALUE_RIGHT, ROW_IN_VALUES, "V")

    p.draw_str(COL_IN2_LABEL, ROW_IN_VALUES, "Iin")
    p.fill_rect(IN2_VALUE_CLEAR_X, ROW_IN_VALUES, IN2_VALUE_CLEAR_W, 8)
    i = fmt_value(a["iin"])
    p.draw_str(COL_IN2_VALUE_RIGHT - len(i) * FONT_W, ROW_IN_VALUES, i)
    p.draw_str(COL_IN2_VALUE_RIGHT, ROW_IN_VALUES, "A")

    bar(p, IN_BAR0_LEFT, IN_BAR0_RIGHT, ROW_IN_BARS, a["vin"], VIN_MAX_MV)
    bar(p, IN_BAR1_LEFT, IN_BAR1_RIGHT, ROW_IN_BARS, a["iin"], IOUT_MAX_MA)


def labels(p, a, invert_vout=False):
    if invert_vout:
        fill_on(p, OUT_COL[0][0], ROW_OUT_LABELS, 4 * FONT_W, 7)
        p.draw_str_inverted(OUT_COL[0][0], ROW_OUT_LABELS, "Vout")
    else:
        p.draw_str(OUT_COL[0][0], ROW_OUT_LABELS, "Vout")
    p.draw_str(OUT_COL[1][0], ROW_OUT_LABELS, "Iout")
    p.draw_str(OUT_COL[2][0], ROW_OUT_LABELS, "Pout")
    p.draw_str(OUT_COL[2][1] - 3 * FONT_W, ROW_OUT_LABELS, "INA")


def values(p, a, invert_vout=False):
    cols = ((a["vout"], "V"), (a["iout"], "A"), (a["pout"], "W"))
    for idx, ((left, right), (val, unit)) in enumerate(zip(OUT_COL, cols)):
        p.fill_rect(left, ROW_OUT_VALUES, right - left, 8)
        s = fmt_value(val)
        x = right - (len(s) + len(unit)) * FONT_W
        if idx == 0 and invert_vout:
            # Inverted video in the real UI (and blinking at 1 Hz).
            fill_on(p, x, ROW_OUT_VALUES, (len(s) + len(unit)) * FONT_W, 7)
            p.draw_str_inverted(x, ROW_OUT_VALUES, s)
            p.draw_str_inverted(x + len(s) * FONT_W, ROW_OUT_VALUES, unit)
        else:
            p.draw_str(x, ROW_OUT_VALUES, s)
            p.draw_str(x + len(s) * FONT_W, ROW_OUT_VALUES, unit)


def out_bars(p, a, skip_vout=False):
    if not skip_vout:
        bar(p, *OUT_BARS[0], ROW_OUT_BARS, a["vout"], VOUT_MAX_MV)
    bar(p, *OUT_BARS[1], ROW_OUT_BARS, a["iout"], IOUT_MAX_MA)
    bar(p, *OUT_BARS[2], ROW_OUT_BARS, a["pout"], POWER_MAX_MW)


def power_bar(p, a):
    p.fill_rect(0, ROW_POWER_BAR, W, 1)
    cap = max(a["vset"] * a["iset"] // 1000, 1)
    ln = min(a["pout"] * W // cap, W)
    if ln:
        p.draw_line(0, ROW_POWER_BAR, ln - 1, ROW_POWER_BAR)


def eff_widget(p, a, flag=None):
    rj(p, ROW_STATUS, COL_EFF_RIGHT, "Eff " + fmt_eff(a["pin"], a["pout"]))
    if flag:
        # The 0-100 % bar's footprint is exactly the right size for "4SW!".
        # The percentage stays on screen right next to it.
        rj(p, ROW_STATUS, EFF_BAR_RIGHT + 1, flag)
    else:
        pct = int(a["pout"] * 100 / a["pin"]) if a["pin"] else 0
        bar(p, EFF_BAR_LEFT, EFF_BAR_RIGHT, ROW_STATUS, pct, 100)


def status_main(p, a, flag=None):
    p.fill_rect(0, ROW_STATUS, W, 8)
    p.draw_str(0, ROW_STATUS, ">MAIN")
    eff_widget(p, a, flag=flag)


def status_vset(p, a, flag=None, invert_set=False):
    p.fill_rect(0, ROW_STATUS, W, 8)
    p.draw_str(0, ROW_STATUS, ">V-SET")
    if flag:
        # ">V-SET" ends at 35; the SET field starts at 74.  38 px of dead space.
        p.draw_str(42, ROW_STATUS, flag)
    text = "SET " + fmt_decimal_1(a["vset"]) + "V"
    x = W - len(text) * FONT_W
    if invert_set:
        # number + unit only, matching `draw_setpoint_right`
        fill_on(p, x + 4 * FONT_W, ROW_STATUS, len(text[4:]) * FONT_W, 7)
        p.draw_str(x, ROW_STATUS, "SET ")
        p.draw_str_inverted(x + 4 * FONT_W, ROW_STATUS, text[4:])
    else:
        p.draw_str(x, ROW_STATUS, text)


def banner(p, a):
    p.fill_rect(0, ROW_STATUS, W, 8)
    p.draw_str(0, ROW_STATUS, f">MAIN 4-SW {a['vin'] // 1000}V/{a['vset'] // 1000}V")


# ── concepts ────────────────────────────────────────────────────────────────

def draw(p, a, invert_vout=False, skip_vout_bar=False):
    header(p, a)
    input_block(p, a)
    labels(p, a, invert_vout=a.get("parked", False))
    values(p, a, invert_vout=invert_vout)
    out_bars(p, a, skip_vout=skip_vout_bar)
    power_bar(p, a)


def baseline(a):
    p = Panel()
    draw(p, a)
    status_vset(p, a) if a["vset_screen"] else status_main(p, a)
    return p


def concept_status(a):
    """Bottom status line carries a "4SW!" flag."""
    p = Panel()
    draw(p, a)
    if a["vset_screen"]:
        status_vset(p, a, flag="4SW!")
    else:
        status_main(p, a, flag="4SW!")
    return p


def concept_invert(a):
    """No new element: the Vout / SET readout inverts and blinks.

    Parked (and therefore reading 0.000 V) the column header takes the
    highlight instead of the meaningless zero; that is the form the firmware
    ships.
    """
    parked = a.get("parked", False)
    p = Panel()
    draw(p, a, invert_vout=not a["vset_screen"] and not parked)
    if a["vset_screen"]:
        status_vset(p, a, invert_set=True)
    else:
        status_main(p, a)
    return p


def concept_bar(a):
    """The Vout column's own bar band becomes the flag."""
    p = Panel()
    draw(p, a, skip_vout_bar=True)
    p.draw_str(0, ROW_OUT_BARS, "4SW!")
    status_vset(p, a) if a["vset_screen"] else status_main(p, a)
    return p


def concept_banner(a):
    """A 4 s banner in place of the tag + efficiency readout, Main only."""
    p = Panel()
    draw(p, a)
    if a["vset_screen"]:
        status_vset(p, a)
    else:
        banner(p, a)
    return p


CONCEPTS = {
    "baseline": "Baseline · what ships today",
    "status": "1 · Status-line flag",
    "invert": "2 · Invert the readout",
    "bar": "3 · Vout-bar flag",
    "banner": "4 · Transient banner",
}

SUB = {
    "baseline": "no notifier; the reference",
    "status": "“4SW!” takes the efficiency bar's slot\non Main, the dead gap on V-SET",
    "invert": "nothing added: the value inverts and\nblinks at 1 Hz while in band",
    "bar": "“4SW!” sits in the Vout column's own\nbar band, right under the reading",
    "banner": "the bottom line becomes a 4 s banner\non Main, then reverts to tag + efficiency",
}


def render_concept(key, case, vset_screen):
    a = dict(case)
    a["vset_screen"] = vset_screen
    band = in_band(a["vin"], a["vset"])
    if key == "baseline" or not band:
        return baseline(a)
    return {
        "status": concept_status,
        "invert": concept_invert,
        "bar": concept_bar,
        "banner": concept_banner,
    }[key](a)


CASE_IN = dict(
    vin=40_000, iin=2_700, vout=30_000, iout=3_334,
    pout=100_020, pin=108_000, vset=30_000, iset=5_000, temps="T1:31.0 T2:36.0",
)
CASE_OUT = dict(
    vin=36_000, iin=3_003, vout=24_000, iout=4_167,
    pout=100_008, pin=108_100, vset=24_000, iset=5_000, temps="T1:31.0 T2:36.0",
)
CASE_PARK = dict(
    vin=40_000, iin=0, vout=0, iout=0,
    pout=0, pin=0, vset=30_000, iset=5_000, temps="T1:31.0 T2:36.0", parked=True,
)

COLS = [
    ("Main · 40 V → 30 V (in band)", CASE_IN, False),
    ("V-SET · editing 30.0 V (in band)", CASE_IN, True),
    ("Main · 36 V → 24 V (buck, control)", CASE_OUT, False),
]

# ── rendering ───────────────────────────────────────────────────────────────

def render_png(p, scale=SCALE):
    img = Image.new("RGB", (W, H), (0, 0, 0))
    px = img.load()
    for y in range(H):
        for x in range(W):
            if p.fb[x + y * W]:
                px[x, y] = (255, 205, 0) if y < ROW_DIVIDER else (120, 200, 255)
    return img.resize((W * scale, H * scale), Image.NEAREST)


def tile(p):
    out = Image.new("RGB", (W * SCALE + 2, H * SCALE + 2), (46, 48, 54))
    out.paste(render_png(p), (1, 1))
    return out


def load_font(size):
    try:
        return ImageFont.load_default(size=size)
    except Exception:
        return ImageFont.load_default()


def compose(rows, path, left_w=260):
    """rows: list of (title, subtitle, [tiles])."""
    pad, gap = 22, 14
    tw, th = W * SCALE, H * SCALE
    head_h = 54
    row_h = th + 46
    width = pad * 2 + left_w + 3 * (tw + gap)
    height = head_h + len(rows) * row_h + pad
    img = Image.new("RGB", (width, height), (22, 23, 26))
    d = ImageDraw.Draw(img)
    f_title, f_small, f_head = load_font(20), load_font(15), load_font(17)

    d.text((pad, 14),
           "nitride-nano OLED · 4-switch notifier concepts · in band when VIN/VSET = 0.70…1.35",
           fill=(235, 238, 242), font=f_head)

    x0 = pad + left_w
    for i, (title, sub, imgs) in enumerate(rows):
        y = head_h + i * row_h
        d.text((pad, y + 6), title, fill=(255, 255, 255), font=f_title)
        for j, line in enumerate(sub.split("\n")):
            d.text((pad, y + 36 + j * 19), line, fill=(150, 156, 166), font=f_small)
        for j, im in enumerate(imgs):
            img.paste(im, (x0 + j * (tw + gap), y + 6))
    img.save(HERE / path)
    return img


def shipped_sheet():
    """The three faces of the shipped notifier, side by side."""
    cols = [
        ("Main · 40 V → 30 V, regulating", CASE_IN, False),
        ("Main · 30 V set, output parked", CASE_PARK, False),
        ("V-SET · editing 30.0 V", CASE_IN, True),
    ]
    imgs = []
    for _, case, vset in cols:
        a = dict(case)
        a["vset_screen"] = vset
        imgs.append(tile(concept_invert(a)))
    compose([(
        "Shipped: the 4-switch notifier",
        "the readout inverts for half of a 1 Hz cycle:\n"
        "the value, its header while parked, or the SET field",
        imgs,
    )], "notifier_shipped.png", left_w=340)


def main():
    for key, title in CONCEPTS.items():
        imgs = [tile(render_concept(key, case, vset)) for _, case, vset in COLS]
        compose([(title, SUB[key], imgs)], f"notifier_{key}.png")

    rows = [
        (CONCEPTS[k], SUB[k],
         [tile(render_concept(k, case, vset)) for _, case, vset in COLS])
        for k in CONCEPTS
    ]
    compose(rows, "notifier_options.png")

    print("40 V / 30 V in band:", in_band(40_000, 30_000), "(1.333, expected True)")
    print("36 V / 24 V in band:", in_band(36_000, 24_000), "(1.500, expected False)")
    for vin, vout, want in ((701, 1_000, True), (700, 1_000, False),
                            (1_349, 1_000, True), (1_350, 1_000, False)):
        assert in_band(vin, vout) == want, (vin, vout)
    print("band boundaries 0.70 / 1.35 exclusive: ok")
    shipped_sheet()
    print("wrote notifier_options.png + notifier_<concept>.png + notifier_shipped.png")


if __name__ == "__main__":
    main()
