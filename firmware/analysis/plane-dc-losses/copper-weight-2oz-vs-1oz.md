# Was 2 oz copper necessary? — nitride-nano power pours

**Short answer: no.** On the Rev2 layout the board's own copper burns
**0.55–0.57 W worst case at 2 oz**; at 1 oz it burns **~1.0 W**. The difference
is **~0.43 W**, or about **0.4 percentage points** at 5 V / 20 A and
**0.05–0.18 pp** at the 240 W operating points. With the underside heatsink that
is **under ~1 °C** of extra temperature rise.

The 35 A figure is not the ripple current — it is the inductor's saturation
rating. Details below.

## 1. The 35 A number is the inductor's Isat, not its ripple

`L1 = 2.2 µH` (Coilcraft XAL1010-222MED) at 1 MHz:

| Parameter | Value |
|---|---|
| Isat (30 % inductance drop) | **34 A** |
| Irms (20 °C rise / 40 °C rise) | 24.5 A / 32 A |
| DCR typ / max | 2.6 / 2.8 mΩ |

At 1 MHz and 2.2 µH the actual ripple is only **~1.7–6.5 A pk-pk** over the
operating range (e.g. 1.7 A pk-pk at 20→5 V/20 A, 4.6 A pk-pk at
48→14.5 V/14.5 A, 6.5 A pk-pk at 24→60 V/4 A). The continuous inductor current
is 20 A in buck and ~21 A at the 12→48 V/5 A boost point.

So the copper sees **~20 A RMS, not 35 A**. If 35 A really flowed, copper loss
would scale by (35/20)² = 3.06× (≈1.7 W at 2 oz, ≈3.1 W at 1 oz), but that is a
fault / 4-switch-transition condition, and the inductor saturates at 34 A before
the PCB copper becomes the limit.

## 2. Results from the existing plane-DC-loss sim

Board revision `d705578` ("Rev2 ordered"), 6 layers, 0.05 mm mesh, 20 °C,
via barrels 25 µm. The 2 oz column is the existing `report.md`; the 1 oz column
is the same solve re-run at `--thickness 35`.

| Operating point | 2 oz (70 µm) | 1 oz (35 µm) | Δ (1 oz − 2 oz) | Δ efficiency |
|---|---:|---:|---:|---:|
| S2 buck 20→5 V, 20 A | 566 mW | 999 mW | **+433 mW** | **0.43 pp** |
| S1 buck 48→5 V, 20 A | 551 mW | 973 mW | +422 mW | 0.42 pp |
| S5 boost 12→48 V, 5 A | 564 mW | 988 mW | +424 mW | 0.18 pp |
| S8 4-switch 24→24 V, 10 A | 387 mW | 675 mW | +288 mW | 0.12 pp |
| S4 buck 48→14.5 V, 14.5 A | 302 mW | 533 mW | +231 mW | 0.11 pp |
| S3 buck 48→18 V, 18 A | 476 mW | 840 mW | +365 mW | 0.11 pp |
| S6 boost 20→48 V, 5 A | 216 mW | 378 mW | +162 mW | 0.07 pp |
| S7 boost 24→60 V, 4 A | 149 mW | 261 mW | +112 mW | 0.05 pp |
| S9 USB-C 48→24 V, 5 A | 49 mW | 89 mW | +40 mW | 0.03 pp |

S3 is above the 240 W rating; it is included because the sim covers it.

At 2 oz the board copper is **3–5 % of the recorded FET loss** (9.61 W at
48→14.5 V/14.5 A, 8.91 W at 48→18 V/18 A). At 1 oz that becomes **5.5–9.4 %**.

The 1 oz loss is not exactly 2× the 2 oz loss: the layer copper doubles, but the
via barrels are fixed at 25 µm plating and stay the same. Vias are ~20 % of the
2 oz loss and ~11 % of the 1 oz loss, so thicker copper does **not** fix via
loss — more vias or thicker plating does.

## 3. Does the heatsink make 2 oz unnecessary?

The board is ~120 × 57 mm (roughly 60–68 cm² of board area), with an aluminium
heatsink covering the underside. The README's thermal sim puts the enclosure at ~38 °C with 10 W of
FET loss and a fan, i.e. roughly **1–2 °C/W**.

- Extra heat at 1 oz: **0.43 W** worst case → **~0.5–1 °C**.
- Even at a pessimistic 3 °C/W: **~1.3 °C**.
- The board temperature is set by the ~10 W of FET loss and the inductor, not
  by 0.4 W of copper loss. In the Rev1 bench data the FETs barely got above
  60 °C while the inductor core ran at ~90 °C, so the FETs have thermal margin;
  a small increase in spreading resistance at 1 oz is not a reliability issue.

Thermally, 1 oz is fine. The board copper (six layers, ~59 cm² per layer) and the
heatsink provide far more ampacity than the 20 A design current needs.

## 4. The cheaper middle ground: 2 oz outer / 1 oz inner

At 2 oz, the layer split at S2 is roughly:

| Layer group | Loss | Share |
|---|---:|---:|
| F.Cu + B.Cu (outer) | 287 mW | 51 % |
| In1–In4 (inner) | 166 mW | 29 % |
| Vias | 112 mW | 20 % |

So the inner layers carry only ~29 % of the copper loss. A **2 oz outer /
1 oz inner** stackup is estimated at **~0.73–0.76 W** worst case — only
**~0.17–0.19 W** worse than 2 oz all, versus **0.43 W** worse for 1 oz all. It
captures roughly **55–60 %** of the 2 oz benefit, often at lower cost if your fab
prices inner layers separately.

(That is an estimate: it doubles the inner-layer sheet resistance and holds the
current distribution fixed. The true mixed-stackup number should be a little
lower because current redistributes to the outer layers. A full solve with
per-layer thickness would be the next step if this matters.)

## 5. Caveats

- **Rev2 layout, DC only.** Rev4 changed the output switch and has more copper
  on the switch-node pours (D1-A is 259 mm² on Rev4 vs 147 mm² on Rev2), so the
  Rev2 numbers are, if anything, pessimistic.
- The sim uses average current on the pulsating switch-node pours. The report
  itself flags this as understating their true ohmic loss. The ripple is small
  (1.7–6.5 A pk-pk), so this is a ~±20 % effect on the copper delta, not a
  change in the conclusion.
- At 1 MHz the skin depth in copper is ~66 µm. 2 oz (70 µm) is about one skin
  depth, so it also has slightly lower AC resistance than 1 oz (35 µm), but the
  ripple RMS is only ~0.5–2 A; the AC loss difference is milliwatts.
- Component resistance is excluded: FET Rds(on), the 2 mΩ shunts, the 2.6–2.8 mΩ
  inductor DCR, ferrites and fuse. For perspective, the inductor DCR alone burns
  **~1.0–1.1 W at 20 A**, about twice the entire board copper loss at 2 oz.
- The project stackup in `nitride-nano.kicad_pro` still says 0.035 mm (1 oz) even
  though the board was ordered at 2 oz. If you switch to 1 oz, update the stackup
  so the fab drawing and the DRC/impedance assumptions match the order.

## Verdict

2 oz on every layer was **not necessary**. It buys ~0.4 pp at 5 V/20 A and
~0.1–0.2 pp at 240 W, and the heatsink makes the thermal difference negligible.
If cost or lead time matters, 1 oz all layers is electrically and thermally
sound. If you want to keep most of the efficiency benefit, order **2 oz outer /
1 oz inner** rather than 2 oz on all six layers.
