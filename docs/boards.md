# Boards: NerdQX and NerdQAxe++

This Mujina drives two boards, both four BM1370s on one TPS53647 core rail
behind an ESP32-S3 that runs a USB bridge firmware:

| | NerdQX (IxTech) | NerdQAxe++ Rev 6.1 |
|---|---|---|
| Bridge firmware | nerdqx-raw, USB `c0de:caf2` | nerdqaxe-raw, USB `c0de:caf1` |
| Chip temperature | each chip's diode (TMUX1109 → TMP451 @ 0x4C) | board sensor + 10 °C (the firmware's estimate; no diodes) |
| Envelope | 495-1250 MHz, 1050-1375 mV | 400-800 MHz, 1050-1250 mV |
| Default / Eco | 777 MHz / 1200 mV, 495 / 1085 | 600 / 1150, 500 / 1120 |
| Regulator trip, input cap | 142 A, 240 W | 95 A, 100 W |
| Fan PID target | 58 °C, P 6 / I 0.1 / D 10 | 55 °C |
| Version rolling | 35 kHz at 777 MHz | 25 kHz at 600 MHz |
| Tuner on a board it hasn't seen | on, max hashrate | off (manual point) |
| Overheat latch | above 70 °C on a chip or the VR | the same |

Everything per model is in `mujina-miner/src/board/profile.rs`, taken from
the NerdQAxePlus firmware (`boards/nerdqx.cpp`, `boards/nerdqaxeplus2.cpp`);
one driver (`board/nerd.rs`) runs both. Board sensors: TMP1075 @ 0x48 (board)
and @ 0x49 (VR), EMC2302 fans @ 0x2E (two channels; on the NerdQAxe++ M1 is
the regulator fan and M2 the ASIC fan; both run the same duty). A NerdQX
whose diodes do not answer runs at the firmware's safety limits (495 MHz /
1150 mV) on the board-sensor estimate, as IxTech's firmware does.

## Bridge firmware and flashing

The web UI's **Flash** page puts the bridge on a board, or stock ESP-Miner
back; see [web-ui.md](web-ui.md#flash). The nerdqx-raw image ships in
`firmware/nerdqx-raw/`; a nerdqaxe-raw image or a stock ESP-Miner factory
image is uploaded on the page.

The bridge holds everything off at boot (chain in reset, rails down) and has
a deadman: 15 s without a control command, the host closing the port, or USB
going away drops the rails and runs the fans at 100%. A hardware watchdog
resets the ESP32 if its firmware stops.

## What Mujina reads per chip

`GET /api/v0/boards/{name}` carries an `asics` array:

| field | meaning |
|---|---|
| `frequency_mhz` | the clock this chip was last given |
| `temperature_c` | the chip's diode (NerdQX) or the board estimate |
| `hashrate_ghs` | the chip's own nonce counter (register 0x90, every 5 s): `Δ × 2^32 / s` |
| `expected_ghs` | nameplate at that clock: MHz × 2040 small cores / 1000 |
| `nonces`, `hw_errors` | nonces attributed to the chip by address range, and those that failed the hash check |
| `error_ghs` | work the chip's own check rejected (register 0x4C); `error / (hashrate + error)` is its error share |
| `best_difficulty` | the best share from this chip since start |
| `version_rolling_hz` | the version-rolling frequency the chip was last given (register 0x10) |

The board also reports `core_setpoint_mv` (what the rail was told),
`core_voltage_smoothed_v` (the measured rail, smoothed as the vr2 firmware
shows it: EWMA α 0.2 per 2 s sample, reset on a 12 mV step) and the raw
reading in `powers`. `input` power (READ_PIN) is what the tuner's power cap
acts on.

## Jobs and version rolling

A new job goes to the chips every **500 ms**, as the firmware does: ntime
rolls once a second and the job in between takes the next extranonce of the
board's range. The chips roll the version bits themselves; how often they
move on is the version-rolling frequency ("VR frequency", the hash counting
number in register 0x10).

**Follow clock** (the default, as in the vr2 firmware): each chip gets the
base frequency scaled by its own clock (`base × clock / default clock`), so
it moves with every clock change the tuner makes; a chip is rewritten when
its value moves by more than 0.5%. **Fixed**: one value for every chip.
Either way the value is capped at 65536 / (2 × job interval) = 65.5 kHz and
floored at 1 kHz. Written live, no re-init; a change restarts the tuner's
measuring window.

## The auto-tuner

A port of the NerdQAxePlus firmware tuner (`main/tuner/tuner_core.cpp`,
`auto_tuner.cpp`): `tuner/core.rs` is the decision logic, `tuner/driver.rs`
the glue (2 s tick, board writes, persistence, API).

The four chips share one rail, so voltage is board-wide; clocks are per
chip, so the tuner runs a **base clock** plus a **trim** per chip (multiples
of 6.25 MHz, −50 to +25). One change per evaluation (the base by 12.5 MHz,
the voltage by +10 / −5 mV, or one chip's trim), then 60 s to settle and
120 s to measure. Each chip is judged on its own counters over the window:

| chip | valid hashrate vs its clock | error share (0x4C) |
|---|---|---|
| stable | ≥ 98% | ≤ 1% |
| marginal | < 98% | > 1% |
| unstable | < 96.5% | > 2% |

In order:
1. **Emergency**: the board under 85% of expected → back to the last proven
   point (or base −50 MHz) and pause 30 min; a second time within 2 h turns
   the tuner off and restores the manual point.
2. **Rail**: measured rail more than 20 mV under the command → rewrite once,
   no climbing until it recovers.
3. **Limits** (hottest chip over the chip limit, fans over the fan cap, VR
   over its limit, input power over the cap, regulator current over 85% of
   the trip) → base −12.5 MHz (at the floor −10 mV); well past a limit it
   steps 25 MHz at once.
4. **Instability**: one unstable chip is trimmed −6.25 MHz instead of
   raising the rail for all four; otherwise +10 mV, or base down without
   voltage headroom.
5. **Stable**: three stable windows in a row prove the point (saved, restored
   on start). With headroom the base climbs; at the top of the range a chip
   with margin runs ahead; a trimmed chip comes back once the rail is 10 mV
   higher; and the voltage is tried 5 mV lower (efficiency mode at once,
   hashrate mode after six stable windows).

**Modes.** *Max hashrate* climbs until a limit stops it. *Efficiency* holds
the clock at the top of the range and walks the voltage down.

Writes are ordered like the firmware: voltage up first, clocks one chip at a
time, voltage down last. Turning the tuner off goes back to the manual point
the same way. No work, paused, or the rail down means hands off.

## Fans

The firmware's fan PID (proportional on error, 2 s sample, 15-100%) holds the
fan target on the hotter of the hottest chip and the VR, or a fixed duty. The
tuner's fan cap keeps the noise down: it backs the clocks off rather than let
the PID push the fans past it.

## Settings

Web UI → Boards → **Tuner & settings**. Saved per board in
`$MUJINA_STATE_DIR/mujina-tuner.json` (carried over once from the older
`mujina-nerdqx-tuner.json`), applied at once and after every restart:

- tuner on/off and mode
- base clock and core voltage ranges (inside the board's envelope)
- fan cap (25-100%), chip limit (50 °C to 3 °C under the shutoff), power
  cap (30 W to the board's input cap)
- fans: PID (target, gains) or a fixed speed
- version rolling: follow clock or fixed, and the frequency
- the manual point (one clock for all chips, a voltage) with the firmware's
  Default and Eco presets
- forget the learned point

"Also apply to the other boards of this model" sends the same changes to
every board with the same profile and saves the mode and fan target in
`mujina.env` for boards not seen yet. `MUJINA_TUNER_MODE` and
`MUJINA_FAN_TARGET_C` only seed a board the tuner hasn't seen.

## API

| | |
|---|---|
| `GET /api/v0/boards/{name}/tuner` | state, phase time left, running point, what is holding it back, per-chip ratio / error share / status / VR, last proven point, recent decisions, settings, fan, manual point, version rolling, presets, board limits |
| `PATCH /api/v0/boards/{name}/tuner` | any of `enabled`, `mode`, `freq_min`, `freq_max`, `volt_min`, `volt_max`, `fan_cap`, `temp_limit`, `power_cap`, `fan{mode, target_c, p, i, d, manual_percent}`, `manual{frequency_mhz, core_voltage_mv}`, `version_rolling{auto, hz}`; 400 and the reason if refused |
| `POST /api/v0/boards/{name}/tuner/reset` | forget the learned point |
| `PATCH /api/v0/boards/{name}/tuning` | clock / voltage by hand, only while the tuner is off (409 otherwise); not saved |
| `PATCH /api/v0/boards/{name}/fan` | direct fan policy; not saved |
| `GET/PATCH /api/v0/logging` | normal / debug, live |

## Development: simulated board

`cargo build --release --features sim`, then `MUJINA_SIM=1
MUJINA_USB_DISABLE=1`: a modelled NerdQX (power ∝ f·V², lagged temperatures,
fan cooling, a silicon limit per chip) with one CPU thread hashing
(`MUJINA_SIM_DUTY`, default 10%) so real shares come back. The tuner, the API
and the web UI can be exercised without hardware. Not in the normal build.
