# NerdQAxe++ thermal tuner

The NerdQAxe++ tuner holds the board's chip temperature at a target you
choose, by moving the clock and the core voltage one notch at a time. Each
NerdQAxe++ board has its own (NerdQX boards run the NerdQX tuner, described
in [boards.md](boards.md#the-auto-tuner)). Code: `mujina-miner/src/tuner/thermal.rs`.

## Turning it on

Web page → **Boards** → the board → **Tuner & settings** → *NerdQAxe++ tuner*:

1. **Tuner** on.
2. **Mode**: *Performance* walks the clock up to the heat limit and adds
   voltage only where the chips need it; *Efficiency* walks the clock down
   for the best J/TH.
3. **Target chip temperature**, 45–66 °C (65 by default).
4. Optionally narrow the **clock range**, **voltage range**, the
   **regulator (VRM) limits** and the **regulator current limit**.
5. **Apply**. Tick *Also apply to the other boards of this model* to set
   every NerdQAxe++ the same way.

A board Mujina hasn't seen starts with the tuner **off**, at the manual
point (the firmware's 600 MHz / 1,150 mV). `MUJINA_THERMAL_TUNE`
(`performance` / `efficiency`) and `MUJINA_THERMAL_TARGET_C` in
`/etc/mujina/mujina.env` change that default for new boards only.

While the tuner is on it is the only thing that sets clock and voltage:
`PATCH /api/v0/boards/{name}/tuning` answers 409 until it is turned off.
Fans are set separately (*Fans* in the same dialog); set the fan target
under the tuner's target, or the fans hold the chips at the target and the
tuner has nothing to climb into (the dialog warns about this).

The tuner's state (learned clock, saved point, settings) is kept per board
in `mujina-thermal-tune.json` in the state folder.

## What it does

| | |
|---|---|
| Envelope | 400-800 MHz, 1050-1250 mV (hard clamps) |
| Notch | 12 MHz, 10 mV; the last clock notch to the range's edge lands on the edge (789 -> 800 MHz) |
| Cadence | one decision per 5 min, from the last 60 s of 2 s samples (needs 15) |
| Settle | 60 s after start, enable, mode change or panic |
| Band | hold inside `[target-3, target+2]` |
| Above target+2 | voltage -10 mV while the chips stay full; once that leaves them short, +10 mV back with -12 MHz, then -12 MHz per decision for the rest of the hot spell |
| Below target-3 | performance: +12 MHz, clock only; efficiency: -12 MHz |
| Chips short (2 decisions in a row, or 1 when far short, below target) | +10 mV, no clock; at 1,250 mV: -12 MHz, and that clock isn't climbed to again for 2 h |
| 68 C average | step down clock and voltage (safety net: both at once) |
| 69 C instantaneous | step down at once, then settle 60 s |
| Hashrate -20% between decisions | revert to the last held point (or -48 MHz if it is the current one) and pause 30 min; a second within 2 h stops the tuning, guards stay on |
| Plateau memory (performance) | a clock held for 3 decisions is remembered; 2 C or more below target it may climb back to it |
| Regulator (VR sensor) | 68 C reading: step down at once; 65 C average: step down, voltage first as above; 60 C average or more: no climbing |
| Rail guard | measured rail > 30 mV under command freezes climbs; the voltage is re-asserted once |
| Core current (average) | over the board's limit (default 90 A, the regulator's rating): voltage first as above; climbs need the window's peak 3 A under the limit |
| Fast guard: current | a reading within 2 A of the regulator's 95 A trip: -24 MHz at once, then settle 60 s |
| Fast guard: rail collapse | measured rail 100 mV or more under command for 4 s: voltage written again, -24 MHz, settle 60 s; the hashrate lost is not counted as a drop |
| Write order | up: voltage, then clock (clock skipped if the voltage write fails); down: clock, then voltage |
| Saved | the operating point after 3 consecutive holds |

The first decision comes about 5 minutes after the board appears. From the
manual point (600 MHz / 1,150 mV), climbing to the thermal ceiling takes one notch
per 5 minutes, as on the firmware. Once a point is saved, the next start
goes straight to it.

## Per-board settings

Set in the dialog above, or with `PATCH /api/v0/boards/{name}/tuner` and a
`thermal` object; kept under the board's serial.

| Setting | Default | Range |
|---|---|---|
| Clock range | 400-800 MHz | inside 400-800, at least one 12 MHz step apart |
| Voltage range | 1,050-1,250 mV | inside 1,050-1,250, at least 10 mV apart |
| Regulator step-down (average) | 65 C | 45-65 C, under the immediate limit |
| Regulator immediate step-down | 68 C | 46-68 C |
| Regulator current limit | 90 A | 40-90 A |

Climbing stops 5 C under the regulator step-down. A clock or voltage outside
a newly set range is moved inside on the next 2 s tick. The regulator limits
can only be lowered: the board still shuts off above 70 C whatever they say.

**Forget learned clock** drops the plateau, the hold count and the saved
operating point; the tuner settles 60 s and climbs again from where the
board is. **Default limits** puts the ranges and regulator limits back.

```bash
API=http://127.0.0.1:7785/api/v0/boards/<name>/tuner
curl -s -X PATCH $API -H 'content-type: application/json' \
  -d '{"enabled": true, "thermal": {"mode": "performance", "target_c": 63}}'
curl -s -X PATCH $API -H 'content-type: application/json' \
  -d '{"thermal": {"freq_max_mhz": 776, "vr_backoff_c": 60}}'
curl -s -X PATCH $API -H 'content-type: application/json' -d '{"thermal": {"reset_limits": true}}'
curl -s -X PATCH $API -H 'content-type: application/json' -d '{"thermal": {"forget_learned": true}}'
```

## Clock and voltage, each on its own

The firmware adds 10 mV with every 12 MHz. Starting low, as these boards
did at 405 MHz / 1,150 mV, that reached 1,250 mV at 525 MHz, long before the
chips needed it, and every step after that was heat for nothing.

Now the tuner checks, every decision, whether the chips get enough voltage
for their clock:

| | short of voltage | full |
|---|---|---|
| Hashrate against clock x 2,040 cores x 4 chips | under 94% | 97% or more |
| Weakest chip against the median chip | under 85% | 90% or more |
| Hardware errors since the last decision | over 0.5% | 0.2% or less |

Any one "short" reading counts; "full" needs all three. Cool, the clock
climbs alone; voltage goes up only once the chips have read short twice in
a row (one reading under 94% happens by chance about once in 30, because the
5-minute hashrate wanders about 3%), or at once when they are far short:
under 88% of expected, a chip under 80% of the median, or errors over 2%,
which no chance reading reaches. Hot, voltage comes down first, as long
as the chips stay full; the first decision they read short, the last 10 mV
goes back and the clock comes down instead.

Hashrate, not only errors, decides "short": starved BM1370 cores stop
returning nonces rather than return bad ones (see the undervolt extension
below). The 69 C and regulator 68 C panics and the 68 C average still step
clock and voltage together, at once: they are the safety net, not tuning.

## Chip health and weak-chip trim

- **Chip health from the chips' own counters.** Every chip's nonce counter
  (register 0x90, read every few seconds) gives its own hashrate, about 8x
  steadier than the share hashrate, so one reading is enough. Goal: 96.5% of
  expected with the weakest chip at 93% of the median. Voltage comes off only
  with 98% / 96% to spare. Without every chip's counter the tuner falls back
  to the share hashrate.
- **Short near the target.** Short chips between the target and the hot line
  get +10 mV with -12 MHz instead of nothing.
- **Hot cuts sized by the board.** Each board learns its own chip degrees per
  watt from its steps (saved with the board, "Heat per watt" in its panel);
  a hot cut sheds the watts that degrees need (up to three notches), and a
  cooling room is waited for.
- **The point table** (`mujina-tune-table.json` in the state directory): what
  each clock and voltage measured on this board. Hot steps go to the healthy
  point with the most TH/s for the watts; short chips go straight to the
  voltage their clock needed; climbs take that voltage along. Rows are
  trusted for a week and kept for a month. Reset on the Boards page clears it.
- **Weak-chip clock trim.** One chip can run up to 48 MHz under the board's
  clock (12 MHz steps), when it alone is short near the target or alone keeps
  the voltage up on the others when warm. Every trim is a trial: kept only if
  that chip's own counter shows it lost no more than 1% of its hashrate,
  else undone and not tried on that chip for 6 h. Given back 12 MHz at a time
  once the chip has its share to spare, after 6 h, or after 20 mV more on the
  board. Trims are saved with the board.

A trim is a per-chip clock write (the same command the NerdQX tuner
uses). A board-wide clock write puts every chip on the new clock, so the
driver writes the trims again right after it; a chip reported more than
8 MHz off its trimmed clock (after a chain reset) gets it written again too.
The chip cards judge each chip against its own clock, so a trimmed chip
doesn't read as weak.

## Regulator current

The NerdQAxe++ core regulator (TPS53647, 3 phases) is set up at bring-up
with a rated current (IMAX) of 90 A and an over-current trip of 95 A, the
same as the stock firmware. At 800 MHz / 1,250 mV a board draws 92-94 A,
and more as its chips warm. In testing, one board reached the trip: the
regulator pulled the rail down to 1.0 V for 1.25 V commanded, the hashrate
fell, the old tuner read that as a hashrate emergency and switched itself
off (saved), the rail sagged again with nothing to re-write it, and the
watchdog restarted Mujina four minutes later.

Current is a
limit like temperature: the evaluation steps down above the board's
current limit and doesn't climb without room under it, and two fast guards
act within seconds on a reading near the trip or a collapsed rail. A
hashrate emergency reverts and pauses rather than switching the tuner off.

The board also reads the regulator's status registers every 2 s. Any fault
or warning (over-current, undervoltage, overtemperature, input) is logged
with its decoded flags, counted and shown on the board card, and the
latched bits are cleared so the next event shows up too.
Output-off and not-power-good count only while the rail is up: they are
set by design before the rail is brought up and after an overheat latch.

## Differences from the firmware

- **Pool outages.** When the board has no pool work (no job, mining paused,
  rail down), samples are discarded and the hashrate baseline is reset, so
  an outage never trips the 20% revert. The 69 C panic still runs.
- **Hashrate measure.** mujina's per-board hashrate is a 5-minute window
  over chip shares (the firmware used a 1-minute average). It is smoother,
  so a real drop can take one more decision to show up as 20%.
- **Reject rate** is not tracked (the firmware only displayed it).
- **Re-climb margin.** The firmware climbs back toward the plateau at any
  temperature under target. Here it waits until the average is 2 C under
  target: one board held at 776 MHz and 66.0 C (target 66),
  re-climbed to 788 MHz and was latched off by the overheat backstop eight
  minutes later (chips 69 C, regulator 70.25 C).
- **Regulator temperature.** The firmware's tuner watches only the chips,
  though its overheat latch also watches the regulator sensor. The tuner
  here steps down at a 68 C regulator reading (2 C before the latch) or a
  65 C average, and won't climb with the regulator at 60 C or more. It
  normally runs 40-50 C, so this only acts when something is wrong.
- **Clock snapping.** The firmware accepted any PLL setting within 2 MHz of
  the request; mujina's hash thread now does the same (before, a request
  like 549 MHz was silently skipped). The tuner keeps the requested value,
  as the firmware did.
- **Persistence.** `mujina-thermal-tune.json` in `MUJINA_STATE_DIR`, keyed by
  board serial: the saved operating point, whether the tuner is on, and the
  board's mode, target and limits.

## Removed: undervolt extension

An optional voltage-trimming extension (`MUJINA_THERMAL_UNDERVOLT`) was
tried and removed. It judged cuts by hardware errors, but
starved BM1370 cores stop returning nonces instead of returning bad ones:
two boards were trimmed from ~12 TH/s to ~3.3 TH/s overnight at a 0.00%
error rate. The tuner follows the firmware's voltage schedule only. A
trimmed voltage left in `mujina-thermal-tune.json` by that extension is
given back automatically at startup, and the variable is ignored.

## Overheat backstop (independent of the tuner)

The NerdQAxe++ driver latches the board off if the ASIC temperature or the
VR sensor goes **above 70 C** (the firmware's defaults): chain into reset,
core and IO rails off, fans to 100%, error logged. The pins are driven
safe again on every 2 s sensor sweep while latched, voltage, clock and fan
commands are refused, and the rail cannot be re-enabled until mujina is
restarted. This runs whether or not the thermal tuner is enabled.

The trip's log line carries the last minute of readings (`last_minute`,
ASIC/VR every 2 s), so a steady climb can be told from a one-reading spike.
A regulator above 60 C is logged once ("regulator running warm") and again
when it is back under 57 C.

The board's sensor sweep now runs every 2 s (was 5 s), the firmware's
loop period, so the tuner, its 69 C panic and the trip all act on fresh
readings. A clock change no longer blocks the sweep while the hash thread
ramps.

## API

```bash
curl -s localhost:7785/api/v0/boards/<name>/tuner | jq .thermal
curl -s -X PATCH localhost:7785/api/v0/boards/<name>/tuner \
  -H 'content-type: application/json' -d '{"enabled": true}'
curl -s -X PATCH localhost:7785/api/v0/boards/<name>/tuner \
  -H 'content-type: application/json' -d '{"thermal": {"target_c": 63}}'
```

`GET` returns state (`SETTLING`, `EVALUATING`, `STEPPING_UP`,
`STEPPING_DOWN`, `CONVERGED`, `CAPPED_HIGH`, `CAPPED_LOW`, `REVERTED`,
`DISABLED`), current clock/voltage, plateau, delivered rail voltage, time to
the next decision and the last 64 decisions. `enabled` persists across
restarts, and so do `mode` and `target_c`.

After a hashrate emergency the board stays at the reverted point and the
tuner pauses 30 minutes, then carries on. A second emergency within two
hours stops the tuning (`stopped: true`, state `REVERTED`) until it is
re-enabled or Mujina restarts; its guards (chip and regulator temperature,
current, rail) keep running meanwhile.

`GET` also reports `current_a` (last reading), `peak_current_a` (peak of the
last window) and `current_trip_a`; the `thermal` object of `PATCH` accepts
`amps_max`.
