# 48 V → 57.4 V: what actually limits it

**Question.** The board is rated 240 W (12 V × 20 A in, ~3.8 A out at 57.4 V after losses).
What happens at 48 V in → 57.4 V out, at 10 A and 15 A input? What gives first —
inductor ripple, capacitor ripple, something else?

**Short answer.** Not the inductor, and not the FETs. 48 V in / 57.4 V out sits
1.6 % below the LT8390A's boost ↔ buck-boost boundary (`VIN/VOUT` = 0.836 vs
0.85 typ), and a normal cold start leaves the part in **4-switch buck-boost**.
That doubles the inductor ripple and, much worse, chops the input current: the
input capacitor bank goes from 1.25 A RMS to 7.7 A RMS. The first *hard* stop is
the LT8390A's peak current limit (20.8 A peak at 15 A in vs 20 A guaranteed
minimum). The first thing to *overheat* is that input ceramic pair.

- **48 V / 10 A (480 W):** works, ~8.4 A out, ~20 W of loss. The input pair is
  the only thing that gets meaningfully hotter (2.1 A/part vs 0.5 A at the
  rated point); the output pair actually runs cooler than at 240 W. The 240 W
  firmware cap has to be raised.
- **48 V / 15 A (690 W):** not guaranteed, and not advisable. Current limit is
  marginal on a worst-case part (folds back at ~14.3 A), input caps are at
  ~3.0 A per 1210, ~30 W of heat.
- **40 V / 15 A (600 W) is easier on the hardware than 48 V / 10 A**, because
  40 V stays in pure boost.

---

## 1. Which region is the LT8390A in?

Region thresholds from the LT8390A datasheet (ratio is `VIN/VOUT`, typ with
min/max over parts):

| transition | min | typ | max |
|---|---|---|---|
| buck → buck-boost | 1.23 | 1.25 | 1.27 |
| buck-boost → buck | 1.31 | 1.33 | 1.35 |
| boost → buck-boost | 0.83 | 0.85 | 0.87 |
| buck-boost → boost | 0.73 | 0.75 | 0.77 |

At 48 V / 57.4 V: `VIN/VOUT` = **0.836**.

That is below the 0.85 boost→buck-boost threshold, so the *static* answer is
"boost, by a hair". But the region has hysteresis, and it is path dependent:

- Cold start: output is 0 V, so the part is in buck; as the output ramps it
  enters buck-boost at 1.25 and only leaves for boost below **0.75**. At 0.836
  it never gets there → **4-switch buck-boost**.
- Coming *up* from a lower input (already in boost), it stays boost until
  0.85, so at 0.836 it would remain boost.

The firmware's auto-tracking picks 36 V for a 57.4 V setpoint, which is safely
boost (`VIN/VOUT` = 0.627). A fixed 48 V XT90 feed does not.

**Bench check:** scope SW1. If SW1 is switching at 48 V in / 57.4 V out you are
in 4-switch; in pure boost SW1 is static (Q1 on, Q2 off). The inductor current
ripple is the other tell: 3.6 A pk-pk = boost, 7.2 A pk-pk = 4-switch.

## 2. The current waveforms

In **boost** (region 4), Q1 is on continuously, Q3/Q4 chop:

```
D = 1 - Vin/Vout = 0.164
dIL = Vin*D/(L*f) = 48*0.164/(2.2u*1MHz) = 3.57 A pk-pk
IL(avg) = Iin
Ipk = Iin + dIL/2
```

In **4-switch buck-boost** (region 3, `VIN <~ VOUT`), the datasheet fixes switch
A on for 80 % of the cycle and B on for the remaining 20 %; C/D chop inside the
A phase. Volt-second balance gives

```
t_AC = 1 - 0.8*Vin/Vout = 0.331        (C on, inductor charging)
t_AD = 0.8 - t_AC       = 0.469        (A and D on, delivering)
t_B  = 0.2                             (B on, inductor dumped into Vout)
dIL  = Vin*t_AC/(L*f) = 48*0.331/2.2  = 7.22 A pk-pk
IL(avg) = Iin/0.8 + ripple correction  (the 0.8 is the 4-switch tax)
Iout = Iin*Vin/Vout
```

So the inductor carries ~1.25× the input current, and the input current is a
pulse train (18 A for 80 % of the period, zero for 20 %) instead of the smooth
inductor current of boost mode. That pulse train is what lands in C8/C9.

## 3. Operating points

Ideal duty, 25 °C Rds(on), no dead-time losses. `Iin` is the input current.

| | 48 V / 10 A, 4-sw | 48 V / 15 A, 4-sw | 48 V / 15 A, boost* | 12 V / 20 A rated |
|---|---|---|---|---|
| region | buck-boost | buck-boost | boost | boost |
| D / t_AC | 0.331 | 0.331 | 0.164 | 0.791 |
| ΔIL (A pk-pk) | 7.22 | 7.22 | 3.57 | 4.31 |
| IL avg (A) | 12.0 | 18.2 | 15.0 | 20.0 |
| IL peak (A) | 14.6 | 20.8 | 16.8 | 22.2 |
| Iout (A) | 8.36 | 12.54 | 12.54 | 4.18 |
| Pin / Pout (W) | 480 / ~460 | 720 / ~690 | 720 / ~690 | 240 / 217 |
| **input cap RMS (A)** | **5.3** | **7.7** | **1.0** | **1.25** |
| output cap RMS (A) | 6.1 | 9.0 | 5.6 | 8.15 |
| Q1 RMS (A) | 11.3 | 16.9 | 15.0 | 20.0 |
| Q4 RMS (A) | 10.3 | 15.4 | 12.5 | 9.1 |

\* what the numbers would be if the part stayed in boost. Not what a cold start
does at 48 V.

At 48 V / 15 A every stress is at or *below* the rated 12 V / 20 A point except
the input capacitors (**6.2×**), the output capacitors (+10 %) and the total
power. Inductor peak is actually lower (20.8 A vs 22.2 A).

## 4. Stress against ratings

| item | 48 V / 10 A | 48 V / 15 A | rating | verdict |
|---|---|---|---|---|
| L1 peak | 14.6 A | 20.8 A | 34 A Isat | 61 % — fine |
| L1 RMS | 12.0 A | 18.2 A | 24.5 A (40 °C) | 74 % — fine |
| L1 ripple | 7.2 A pp (60 %) | 7.2 A pp (40 %) | — | high but the part is oversized |
| Q1–Q4 conduction | 0.36 W | 0.81 W | 101 A, 1.2 mΩ | fine |
| R9 (2 mΩ 1206) | 0.29 W | 0.67 W | 1 W @ 70 °C, 31 A | hot; *less* than the 0.80 W at 12 V / 20 A |
| **C8/C9 (2× 10 µF 100 V 1210)** | **5.3 A (2.1 A/part)** | **7.7 A (3.0 A/part)** | ~2–3 A/part\* | **first thermal margin to go at 15 A** |
| C16/C28 (output pair) | 6.1 A (2.4 A/part) | 9.0 A (3.5 A/part) | ~2–3 A/part\* | hottest at 15 A; +10 % on rated |
| C7 / C14 (100 µF polymer) | ~1.1 / 1.2 A | ~1.5 / 1.8 A | 3.28 A @ 100 kHz | fine |
| F1 (20 A fuse) | 10 A (50 %) | 15 A (75 %) | 20 A | 75 % is the continuous derating edge |
| LT8390A peak limit | 14.6 A | 20.8 A | 20 A min / 25 A typ | OK / **marginal** |
| total loss | ~20 W | ~30 W | 24 W at the hottest tested point | co-limit |

\* The vendor does not publish a ripple rating for the FS32X106K101EGG. 2–3 A
per 1210 X7R part is the usual 20 °C-rise figure; 3.0–3.5 A puts them at
30–50 °C of self-heating on top of the board temperature.

Loss numbers are the site's empirical model (which is anchored to the bench
points) plus ~2–4 W for the 4-switch penalty; ±3 W.

## 5. What actually breaks first

1. **LT8390A peak current limit — the first hard stop.**
   The cycle-by-cycle threshold is 50 mV typ / **40 mV min** across R9 = 2 mΩ,
   i.e. 25 A typ / 20 A min. At 15 A input in 4-switch, Ipk = 20.8 A.
   A typical part passes with 17 % margin; a min-spec part folds back at about
   **14.3 A input** (688 W). At 10 A input, Ipk = 14.6 A and there is 27 %
   margin to the guaranteed minimum. This is silicon, not magnetics.

2. **Input 10 µF ceramics (C8/C9) — the first thermal limit.**
   3.0 A per part at 15 A input, 2.1 A at 10 A, against 0.49 A per part at the
   rated 12 V / 20 A point. They are the only passive that gets dramatically
   worse, and they sit right next to Q1/Q2. At 10 A they are inside the usual
   2–3 A/part window; at 15 A they are not.

3. **Total heat / the 80 °C NTC.**
   ~30 W at 690 W vs 24 W at the hottest measured point (14 V, 17.2 A →
   217 W). The enclosure sim was done at 10 W; the real 240 W point already
   runs 24 W, so 30 W is plausible with the fan but close to the NTC trip.

4. **Output ceramics (C16/C28).** 9.0 A at 15 A input, ~10 % above the rated
   point's 8.15 A. Already the hottest passives at 240 W; not a new failure,
   just more of the same.

5. **Not the problem:** the inductor (20.8 A peak vs 34 A sat, 18.2 A RMS vs
   24.5 A), the FETs (0.8 W total conduction, a few W switching), R9 (0.67 W
   vs 0.80 W at rated), the fuse (15 A on 20 A), the 100 µF polymers, the PCB
   copper (~0.4 W at 18 A).

## 6. So: 10 A or 15 A?

**48 V / 10 A — yes, with caveats.** 480 W in, ~460 W out, 8.4 A at 57.4 V.
The power stage is fine (inductor peak 14.6 A, FETs cold, output caps below
the rated point). The input caps run at 2.1 A per part and the board makes
~20 W. You must raise `POWER_MAX_MW` (240 W) and the input power cap, or the
firmware will clamp it to 4.2 A out. Watch the caps and the 80 °C NTC.

**48 V / 15 A — not guaranteed, and not advisable.** 690 W, 2.9× the rating. A
min-spec LT8390A current-limits around 14.3 A; the input ceramics are at
~3.0 A each and the output pair at ~3.5 A; ~30 W of heat. If you must run
48 V, treat ~14 A as the ceiling and add two to four more 10 µF at the input.

## 7. The better operating point: 40 V, not 48 V

For 57.4 V out, guaranteed boost needs `VIN/VOUT < 0.73`, i.e. **Vin ≤ 42 V**.
The firmware's Auto-tracking is stricter still (`AUTO_TRACK_BOOST_MAX_RATIO_PCT
= 70`), so it prefers 36 V for a 57.4 V setpoint — the gentlest step-up rail.
But the EPR rails are budgeted at 5 A, so 36 V is only 180 W; above that the
chooser falls back to 48 V, which is exactly the 4-switch band. At 600–700 W
USB-C cannot supply it at all, so this is an XT90/bench-supply question.
40 V is comfortably inside:

| | 40 V / 15 A (boost) | 48 V / 15 A (4-sw) | 48 V / 10 A (4-sw) |
|---|---|---|---|
| Pin / Pout | 600 / ~580 W | 720 / ~690 W | 480 / ~460 W |
| ΔIL | 5.5 A pp | 7.2 A pp | 7.2 A pp |
| IL peak | 17.8 A | 20.8 A | 14.6 A |
| input cap RMS | **1.6 A** | **7.7 A** | **5.3 A** |
| output cap RMS | 7.0 A | 9.0 A | 6.1 A |
| loss | ~25 W | ~30 W | ~20 W |

40 V / 15 A delivers 25 % more power than 48 V / 10 A with **3.3× less**
input-cap ripple and a lower inductor peak. If the 48 V is fixed (XT90, 48 V
AVS), accept the 4-switch tax or add input ceramics.

## Caveats

- Ideal volt-second balance; ignores Rds(on)/DCR drops, dead time, and the
  LT8390A's 25 ns shoot-through delay.
- Rds(on) at 25 °C; at 100 °C the FET conduction roughly +40 % (still <1.5 W).
- The 4-switch 80/20 pattern is from the datasheet; the exact A/B timing at the
  region boundary may differ slightly.
- 1210 ripple ratings are not specified by the vendor; the 2–3 A/part figure
  is a typical 20 °C-rise number, not this part's datasheet.
- The region is hysteresis-dependent. Everything above assumes the cold-start
  path, which is the one a bench test will take. Scope SW1 to confirm.

## 8. The maximum safe operating point

Scanned `Vin` × `Vout` with the constraints that actually bind, using the
worst-case (not typical) silicon and the same cap-stress envelope the board has
already been run at:

| constraint | limit | why |
|---|---|---|
| mode | `VIN/VOUT ≤ 0.73` (boost) or `≥ 1.35` (buck) | outside the 4-switch band, guaranteed by the datasheet min threshold |
| LT8390A peak | `Ipk ≤ 20 A` | 40 mV min / R9 = 2 mΩ |
| input fuse | `Iin ≤ 16 A` | 80 % of the 20 A F1, standard continuous derating |
| output fuse | `Iout ≤ 16 A` | 80 % of F2 |
| cap banks | `≤ 8.0 A RMS` (≈3.0 A/part) | the 7.7 A the board already runs at 240 W |
| inductor | `≤ 20 A RMS`, `≤ 27 A pk` | 80 % of 24.5 A / 34 A |
| output voltage | `≤ 57.4 V` | 91 % of the 63 V polymer |
| loss | `≤ ~27 W` | just over the 23.7 W measured at 240 W |

At 57.4 V out the maximum is a **pure boost at 41 V in** — 41 V is the highest
input that still guarantees boost (`41/57.4 = 0.714 < 0.73`). 42 V is already
0.732 and can drop back into 4-switch on a min-threshold part.

| point | Vin | Iin | Pout | Iout | Ipk | fuse | out caps | loss | verdict |
|---|---|---|---|---|---|---|---|---|---|
| comfortable | 40 V | 15.0 A | 575 W | 10.5 A | 17.8 A | 75 % | 2.8 A/part | 25 W | recommended |
| **safe max** | **41 V** | **16.0 A** | **629 W** | **11.4 A** | **18.7 A** | **80 %** | **2.9 A/part** | **27 W** | **the number** |
| edge | 41 V | 17.3 A | 681 W | 12.4 A | 20.0 A | 87 % | 3.1 A/part | 30 W | every margin at zero |
| not safe | 42 V | 17.3 A | 697 W | 12.7 A | 19.9 A | 86 % | 3.1 A/part | 30 W | 4-switch on a min part |

**The fuse is what sets 629 W, not the converter.** At 41 V the order of walls is:

1. **F1 at 16 A (80 %)** → 629 W out.
2. **LT8390A peak limit** at `Iin = 20 − ΔIL/2 = 17.34 A` → 681 W out.
3. **Output caps** at 8.1 A bank (`Iin = 17.7 A`) → 725 W out.
4. **Inductor** at 27 A peak → far beyond the fuse.

So the converter itself is good for ~680 W; the 20 A fuse and the 2 mΩ sense
resistor are the two things standing between 630 W and 700 W.

If the output is allowed to drop, a 54–56 V → 41.4 V buck gives ~650–660 W with
the same fuse — about 3 % more, not worth changing the setpoint for.

To go past ~680 W: 30 A fuse first (then the current limit is the wall at
~680 W); lower R9 to 1.5 mΩ (raises the peak limit to 33 A, but changes the
current-mode loop and the ISMON scaling) plus more output ceramics; then the
inductor and the two-phase question.

**Setup:** raise `POWER_MAX_MW` to ≥650 000 and the input power cap, set
41 V / 57.4 V / Iset ≥ 12 A, confirm SW1 is static (boost), and check F1 and
C16/C28 with a thermal camera after 30 minutes. The 80 °C NTC is the backstop.
