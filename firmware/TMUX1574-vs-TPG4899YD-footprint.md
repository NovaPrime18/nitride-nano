# TMUX1574RSV vs TECH PUBLIC TPG4899YD — package & footprint comparison

Prepared for U7 on `/home/tj/nitride-nano/PCB/nitride-nano.kicad_pcb`.

## Verdict

| Question | Answer |
|---|---|
| Same package? | **Yes.** Both 16-pin no-lead, 1.8 × 2.6 mm body, 0.4 mm pitch, **no exposed pad**. |
| Can I keep the existing footprint? | **Yes.** `Package_DFN_QFN:UQFN-16_1.8x2.6mm_P0.4mm` accepts both parts. |
| Can I just swap the part? | **No.** Pinout is completely different — the footprint stays, the fan-out does not. |

So: keep the package you like, keep the land pattern, but budget a small re-route
(9 of 16 nets move) rather than a drop-in substitution.

## What was compared

| | TMUX1574RSVR (C2673120) | TPG4899YD (C46472313) |
|---|---|---|
| Footprint in design | `Package_DFN_QFN:UQFN-16_1.8x2.6mm_P0.4mm` (tag `Texas_RSV0016A`) | JLC/EasyEDA `WQFN-16_L2.6-W1.8-P0.40-BL` |
| Geometry source | KiCad 10 official library + TI `qfnd836` | JLCEDA/EasyEDA official library, part C46472313 |
| Body | 1.8 × 2.6 mm | 1.8 × 2.6 mm |
| Pins / pitch | 16 / 0.4 mm | 16 / 0.4 mm |
| Exposed pad | none | none |

## Land pattern, pin by pin

Both normalised to the same orientation (body 1.8 mm in X, 2.6 mm in Y).
Units mm; `cx,cy` = pad centre, `w,h` = pad size.

| pin | KiCad cx | cy | w | h | JLC cx | cy | w | h | Δcx | Δcy |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | -0.800 | -0.600 | 0.900 | 0.200 | -0.726 | -0.600 | 0.663 | 0.200 | +0.074 | 0.000 |
| 2 | -0.850 | -0.200 | 0.800 | 0.200 | -0.776 | -0.200 | 0.565 | 0.200 | +0.074 | 0.000 |
| 3 | -0.850 | 0.200 | 0.800 | 0.200 | -0.776 | 0.200 | 0.565 | 0.200 | +0.074 | 0.000 |
| 4 | -0.850 | 0.600 | 0.800 | 0.200 | -0.776 | 0.600 | 0.565 | 0.200 | +0.074 | 0.000 |
| 5 | -0.600 | 1.250 | 0.200 | 0.800 | -0.600 | 1.179 | 0.225 | 0.550 | 0.000 | -0.071 |
| 6 | -0.200 | 1.250 | 0.200 | 0.800 | -0.200 | 1.179 | 0.225 | 0.550 | 0.000 | -0.071 |
| 7 | 0.200 | 1.250 | 0.200 | 0.800 | 0.200 | 1.179 | 0.225 | 0.550 | 0.000 | -0.071 |
| 8 | 0.600 | 1.250 | 0.200 | 0.800 | 0.600 | 1.179 | 0.225 | 0.550 | 0.000 | -0.071 |
| 9 | 0.850 | 0.600 | 0.800 | 0.200 | 0.776 | 0.600 | 0.565 | 0.200 | -0.074 | 0.000 |
| 10 | 0.850 | 0.200 | 0.800 | 0.200 | 0.776 | 0.200 | 0.565 | 0.200 | -0.074 | 0.000 |
| 11 | 0.850 | -0.200 | 0.800 | 0.200 | 0.776 | -0.200 | 0.565 | 0.200 | -0.074 | 0.000 |
| 12 | 0.850 | -0.600 | 0.800 | 0.200 | 0.776 | -0.600 | 0.565 | 0.200 | -0.074 | 0.000 |
| 13 | 0.600 | -1.250 | 0.200 | 0.800 | 0.600 | -1.179 | 0.225 | 0.550 | 0.000 | +0.071 |
| 14 | 0.200 | -1.250 | 0.200 | 0.800 | 0.200 | -1.179 | 0.225 | 0.550 | 0.000 | +0.071 |
| 15 | -0.200 | -1.250 | 0.200 | 0.800 | -0.200 | -1.179 | 0.225 | 0.550 | 0.000 | +0.071 |
| 16 | -0.600 | -1.250 | 0.200 | 0.800 | -0.600 | -1.179 | 0.225 | 0.550 | 0.000 | +0.071 |

Pad envelope: KiCad x ±1.250 / y ±1.650 · JLC x ±1.058 / y ±1.454.

### Reading this

* **Pitch and pin positions match.** Maximum centre deviation is 0.074 mm, well inside
  placement and solder tolerances. Pin 1 sits at the same corner in both.
* **Pad lengths differ.** Ti's recommended pattern uses 0.80 mm pads; the JLC library
  uses 0.565 mm, pulled back ~0.24 mm toward the body. Pad widths are effectively equal.
* **The existing KiCad footprint is the more forgiving of the two** — its pads extend
  ~0.19 mm further outboard, giving more toe fillet. A part laid out for the JLC
  pattern still lands correctly on the KiCad pads; the reverse is also true.
* Both use an elongated pin-1 pad (KiCad 0.90 vs 0.80; JLC 0.663 vs 0.565) — same
  marking convention, no ambiguity.

**Conclusion: keep `Package_DFN_QFN:UQFN-16_1.8x2.6mm_P0.4mm` as-is. No footprint
change is needed to use TPG4899YD.**

## Pinout — where it breaks

TMUX1574RSV (TI datasheet, RSV column) vs TPG4899YD (JLCEDA/EasyEDA official symbol):

| pin | TMUX1574 (current) | your net | TPG4899YD | clone role |
|---:|---|---|---|---|
| 1 | S1B | `IAMP-In` | NC1 | ch1 throw |
| 2 | D1 | `ISP-L` | **SEL** | select |
| 3 | S2A | `SENSE_N` | NO2 | ch2 throw |
| 4 | S2B | `IAMP-Ref-In` | COM2 | ch2 common |
| 5 | D2 | `ISN-L` | NC2 | ch2 throw |
| 6 | GND | `GND` | GND | ground |
| 7 | D3 | `Net-(U1-VC)` | NO3 | ch3 throw |
| 8 | S3B | `Net-(U7-S3B)` | COM3 | ch3 common |
| 9 | S3A | `Net-(U7-S3A)` | NC3 | ch3 throw |
| 10 | D4 | unused | NC | *no connect* |
| 11 | S4B | unused | NO4 | ch4 throw |
| 12 | S4A | unused | COM4 | ch4 common |
| 13 | **EN** (tied GND) | `GND` | NC4 | ch4 throw |
| 14 | VDD | `+3V3` | VCC | supply |
| 15 | **SEL** | `/Converter/High-Gain` | NO1 | ch1 throw |
| 16 | S1A | `SENSE_P` | COM1 | ch1 common |

Only pin 6 (GND) and pin 14 (supply) are identical. Note the clone has **no enable
pin** — pin 13 becomes a throw of unused channel 4, so the current GND tie there must
be dropped.

## Net moves required

Assuming standard convention for the clone (SEL = 0 → NC, SEL = 1 → NO), preserving
the existing SEL polarity of `High-Gain`:

| net | from pin | to pin |
|---|---:|---:|
| `/Converter/High-Gain` (SEL) | 15 | **2** |
| `ISP-L` (ch1 common) | 2 | **16** |
| `SENSE_P` (ch1, SEL=0) | 16 | **1** |
| `IAMP-In` (ch1, SEL=1) | 1 | **15** |
| `SENSE_N` (ch2, SEL=0) | 3 | **5** |
| `ISN-L` (ch2 common) | 5 | **4** |
| `IAMP-Ref-In` (ch2, SEL=1) | 4 | **3** |
| `Net-(U1-VC)` (ch3 common) | 7 | **8** |
| `Net-(U7-S3B)` (ch3, SEL=1) | 8 | **7** |
| `Net-(U7-S3A)` (ch3, SEL=0) | 9 | 9 *(no change)* |
| `GND` (EN) | 13 | — *(drop; pin 13 = NC4)* |
| `GND` | 6 | 6 *(no change)* |
| `+3V3` | 14 | 14 *(no change)* |

Net effect: a 4-cycle on pins {1, 2, 15, 16}, a 3-cycle on {3, 4, 5}, and a swap on
{7, 8}. Unused channel 4 (11, 12, 13) stays unconnected.

## Caveats before you commit

1. **SEL/NC/NO polarity is assumed, not confirmed.** The TECH PUBLIC datasheet PDF is
   image-only, so the truth table could not be read. If the clone's convention is
   inverted, every NC/NO assignment above flips and the `High-Gain` polarity inverts
   too. Verify against a physical sample or a readable datasheet first.
2. **No enable function.** TMUX1574 gives you a real EN pin (hi-Z all channels). The
   clone is always on. Here EN is tied low, so behaviour is unchanged — but that is a
   property of this design, not of the part swap.
3. **Electrical differences remain** (from part 1 of this review): 85 °C max vs 125 °C,
   no powered-off / fail-safe protection, no beyond-supply operation, 700 MHz vs 2 GHz,
   and different Ron (1.5 Ω vs 2 Ω).
4. **Do not mix parts on one footprint.** There is no net assignment valid for both:
   pin 15 must be SEL on the TMUX and a throw on the clone. A single layout cannot
   serve both — pick one per build.
