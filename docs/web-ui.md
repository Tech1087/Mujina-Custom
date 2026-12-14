# Web UI

`mujina-minerd` serves its own web UI on `MUJINA_UI_LISTEN` (default
`0.0.0.0:8088`; `off` turns it off), over HTTPS when the installer set it up.
One service, nothing else to run. The same listener serves the REST API
(`/api/v0/...`) and Swagger (`/swagger-ui`). Anyone on your LAN can view the
pages; every change needs the admin password (the **Log in** button at the
top right; see [security.md](security.md)). `MUJINA_API_LISTEN` (default
`127.0.0.1:7785`) serves the API alone on this machine for the CLI, the TUI
and the watchdog.

The layout follows the screen: on a phone the tabs become a scrolling strip
and the cards stack in one column.

**First run.** Until an admin password is set, the page asks for the setup
code the installer printed and a new password. Then, if no mining source is
set up, it opens **Settings → Mining source** with the node finder already
run.

Outside requests, all made by the miner (never the browser): the BTC price
from mempool.space every 5 minutes (Settings switches it off), and GitHub's
release list for stock firmware, only while the Flash page asks for it.

## Pages

**Dashboard.** While boards are on a fallback, a line at the top says
where and why. Ring gauges for hashrate (10-minute average against what the
chips' clocks should give), efficiency, input power, the hottest chip against
the shutoff, and shares a minute against the target. The hashrate chart
(10 minutes, hour, day), a card per chain (mining height and template age,
blocks found, best share this session and all time, solo odds, network
difficulty and hashrate, shares), the share path (new work to the chips, a nonce to its source, Core's new tip to
work, the share check) and a row per board.

**Boards.** Per board: hashrate over 1 minute, 10 minutes, 1 hour and 1 day,
expected, clock, core voltage (set, measured smoothed, raw), input and core
power, chip and VR temperatures, fans, hardware errors; the tuner's state,
what is holding it back, its last window, the proven point, version rolling,
limits and its recent decisions; a tile per ASIC (clock and trim, hashrate
now and over 10 minutes against expected and against the other chips, its
share of the nonces against the split its clock should earn and the z-score,
0x4C error share, what the tuner made of it, version rolling, best share,
health); charts of the board's hashrate, each chip's hashrate and each
chip's temperature. **Tuner & settings** opens every setting in
[boards.md](boards.md#settings). With more than one lane on, Pool / BTC /
BCH buttons pick what the board mines (saved as `MUJINA_BOARD_CHAINS`,
applied at once).

Chip health uses the firmware's rules: each chip's 10-minute hashrate,
normalised to its own clock, against the other chips (−3% drift, −5% check,
after 5 minutes), and a z-score of its nonce count against its clock-time
split (−3.5 drift, −5 check, once 50 nonces are expected); an error share
over 2% is flagged.

**Bitcoin, Bitcoin Cash.** Each node over its own RPC (cookie, or
rpcuser/rpcpassword from bitcoin.conf): sync progress and an ETA, height and
tip age, difficulty and network hashrate, peers, mempool, fee estimates,
disk, traffic, the retarget and the halving (Core), the next-block template
(Core), recent blocks with who mined them (from the coinbase; "You" for
yours), peers, chain tips, the config
without passwords, and what Mujina is doing on that chain (shares, best,
found blocks, odds, last reject).

**System** (read only). CPU per core, load, memory, the governor and energy preference,
network, temperatures, disks and the node folders' sizes, NVMe drives, the
systemd services (state, restarts, memory, nice / IO class) and the daemons'
processes.

**Logs.** Mujina's journal, Core's / BCHN's debug.log, live,
with a filter. **Download debug bundle**: a text file with a summary (nodes,
merged mining, boards, every chip), `systemctl status` and the units, the
configs with passwords hidden, versions, the machine (USB devices, serial
ports, disks, governor), kernel USB / memory / thermal messages, and every
log for the last 1, 6, 24 or 72 hours.

**Flash.** See below.

**Pool.** While a pool runs (in use, or as a fallback): the pool, its
difficulty, shares with the pool's answers, jobs and events. With a backup
pool running too, **Pool 1** / **Pool 2 (backup)** switch between them (the
one the boards mine is shown first). A pool that refused Mujina gets a box
at the top: what it answered, what that means, and what to do.

**Settings.**

- **Mining source**: a card per lane (Pool, Bitcoin, Bitcoin Cash) with its
  state (in use, a fallback and what it is doing, or off) and **Change** /
  **Turn off** (a lane turned off stays a fallback) / **Mine to it now**;
  the Pool card's **backup pool**; the **Fallback** panel (the chain in
  order, what each step is doing, and the switch for falling back to lanes
  not in use); **Nodes on this machine** (the node
  finder) with **Mine to it?** per node; **Enter one by hand**; and **Which
  board mines what**. Linking a node runs the test checklist first, and
  every fix is shown as a diff and confirmed with the password. All of it
  applies at once, without a restart. See
  [mining-sources.md](mining-sources.md).
- **Security**: change the password, API tokens, **Node changes** (every
  fix the page made, with **Undo**).
- **Controls**: pause / resume, restart Mujina (it exits cleanly and
  systemd starts it again; the page waits for it), debug logging (live), the
  price lookup, the miner name.
- **mujina.env**: the settings the page may change (tuner mode and fan
  target for new boards, share rate, template refresh, log level, watchdog,
  lanes, board chains, failover, coinbase tag, worker name) with Save, or
  Save and restart for the few that need it; the rest is shown read-only.
  The file keeps its comments and order; the previous one is kept as
  `mujina.env.bak`. Mining settings saved here apply at once.

What the page remembers across restarts (best shares, found blocks, shares
all time, a day of hashrate history, its settings) is in
`$MUJINA_STATE_DIR/console-state.json`.

## Flash

Put the bridge firmware on a board so Mujina drives it, or put stock
ESP-Miner back. Images are merged ESP32-S3 images written at 0x0 (bootloader,
partition table and app). Each is checked before it is offered: an ESP32-S3
image header at 0x0 and a partition table at 0x8000; a bundled image also
against its `SHA256SUMS`. App-only update files (`esp-miner.bin`,
`www.bin`) are refused.

- **Bundled**: the NerdQX bridge (`firmware/nerdqx-raw/`) and the
  NerdQAxe++ bridge (`firmware/nerdqaxe-raw/`).
- **Official stock firmware from GitHub**: the release files of
  `shufps/ESP-Miner-NerdQAxePlus`, the same ones ESP-Miner's own update
  installs; downloaded into the list on request.
- **Uploaded**: anything added on the page, e.g. your own ESP-Miner build's
  `esp-miner-factory-*.bin`; each with a name, a kind (raw or stock) and its
  board.

Downloaded and uploaded images are kept in `$MUJINA_STATE_DIR/firmware/`.

The page lists the boards on USB: raw boards (`c0de:caf2` NerdQX,
`c0de:caf1` NerdQAxe++, with the name Mujina mines with them under) and
ESP32-S3s on stock firmware or in their bootloader (`303a:1001`). An image
can only go on the board it is for; for an ESP32-S3 on stock firmware, which
does not say which board it is on, you pick.

**Stock → raw** is one click: the stock firmware leaves the ESP32-S3's
USB-Serial-JTAG up, which resets the chip into its ROM bootloader. The image
is written and verified, the chip restarts, and Mujina starts the board
within a few seconds.

**Raw → stock** (or a newer raw): Mujina stops driving the board first
(chips parked, rail off) and leaves it alone. A board on raw firmware 0.1.1
or newer then restarts into its bootloader on request, in one click. An
older raw build cannot; the page asks you to **hold BOOT, unplug the USB
cable, plug it back in and let go**. The bootloader shows up, the
image is written and verified, and the board restarts. Going to stock, it
leaves Mujina and runs ESP-Miner on its own (set it up on its Wi-Fi access
point if it asks). If the bootloader does not show up within 5 minutes, or
you cancel, or the write fails, Mujina takes the board back.

A failed write leaves the flash incomplete; it is always safe to try again
the same way (hold BOOT while plugging in).

The flasher is [espflash](https://github.com/esp-rs/espflash) as a library
(ROM bootloader protocol with the flasher stub, compressed writes, MD5
verify), run by mujina itself; Linux only.
