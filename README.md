# Mujina-Custom

Open-source mining software for **NerdQX** and **NerdQAxe++ Rev 6.1**
boards over USB. Mine to a pool, or solo to your own **Bitcoin Core** and
**Bitcoin Cash Node**, pick per board which one each board mines, tune
every board from one web page on your phone or desktop, and keep your
nodes clear of bad peers.

> **This is a fork** of [256foundation/mujina](https://github.com/256foundation/mujina),
> the 256 Foundation's open-source mining firmware, by its authors and
> contributors. It is not an official 256 Foundation release. For Mujina
> itself and the hardware it supports (Bitaxe, EmberOne00), go upstream.
> [What this fork adds and changes](#compared-with-upstream-mujina) is
> listed below.

**Contents**

- [At a glance](#at-a-glance)
- [Screenshots](#screenshots)
- [Supported hardware](#supported-hardware)
- [Requirements](#requirements)
- [Install](#install)
- [First run](#first-run)
- [Features](#features)
  - [Mining sources (lanes)](#mining-sources-lanes)
  - [Setting up a node from the page](#setting-up-a-node-from-the-page)
  - [Tuning your boards](#tuning-your-boards)
  - [Board safety](#board-safety)
  - [Flashing boards](#flashing-boards)
  - [The web page](#the-web-page)
  - [Security](#security)
  - [peer-guard: protect your nodes](#peer-guard-protect-your-nodes)
  - [Scripts, API and command line](#scripts-api-and-command-line)
- [Day to day](#day-to-day)
- [Updating](#updating)
- [Network: ports and outside connections](#network-ports-and-outside-connections)
- [Where things are kept](#where-things-are-kept)
- [Troubleshooting and FAQ](#troubleshooting-and-faq)
- [Compared with upstream Mujina](#compared-with-upstream-mujina)
- [Documentation](#documentation)
- [Before you mine](#before-you-mine)
- [Support](#support)
- [License](#license)

## At a glance

| | |
|---|---|
| **Boards** | NerdQX and NerdQAxe++ Rev 6.1, one or many, over USB |
| **Mine to** | a pool (Stratum V1 or V2), your own Bitcoin Core, your own Bitcoin Cash Node, or several at once |
| **Per board** | each board mines Pool, BTC or BCH; change it live, no restart |
| **Tuning** | an auto-tuner for each board model, plus fans, voltage, clocks and presets, all from the page |
| **Solo payout** | 100% of a block found on your own node goes to your address; there is no default address and no fee |
| **Setup** | one installer; node finder, test checklist and one-click fixes on the page |
| **Security** | admin password for every change, HTTPS, LAN-only, API tokens |
| **Nodes** | optional **peer-guard** bans spy nodes, crawlers and other chains' nodes |
| **System** | Ubuntu 24.04; Mujina runs as its own user and changes no system tuning |

## Screenshots

From a test setup: two simulated boards (one NerdQX, one NerdQAxe++), Bitcoin
Core and Bitcoin Cash Node on regtest, and two local test pools. Every
address is a published test vector. On regtest nearly every share is a
block, hence the block counts and 100% odds.

**Dashboard**: hashrate against what the boards should do, efficiency,
power, the hottest chip, each chain, the share path and every board.

![Dashboard](docs/images/dashboard.png)

**A board**: its figures, the NerdQX tuner at work (what holds it back, its
recent decisions), each chip, and the history charts.

![A board on the Boards page](docs/images/board.png)

**Tuner & settings**: the tuner, fans, version rolling and the manual
point, per board.

<p align="center"><img src="docs/images/tuner.png" alt="Tuner and board settings" width="520"></p>

**Settings → Mining source**: the lanes, the backup pool and the fallback
chain, here with pool 1 down and its boards on pool 2.

![Mining source and fallback](docs/images/mining-source.png)

**Pool page** on the backup pool, with the fallback note on top.

![Pool page](docs/images/pool.png)

**Bitcoin page**: your node, and what Mujina is mining on it.

![Bitcoin page](docs/images/bitcoin.png)

## Supported hardware

| | NerdQX | NerdQAxe++ Rev 6.1 |
|---|---|---|
| Chips | 4 × BM1370 | 4 × BM1370 |
| Firmware on the board | nerdqx-raw USB bridge (`c0de:caf2`) | nerdqaxe-raw USB bridge (`c0de:caf1`) |
| Clock / core voltage range | 495–1250 MHz, 1050–1375 mV | 400–800 MHz, 1050–1250 mV |
| Firmware default / Eco | 777 MHz / 1200 mV, 495 / 1085 | 600 / 1150, 500 / 1120 |
| Chip temperature | each chip's own diode | board sensor estimate |
| Auto-tuner | [NerdQX tuner](#nerdqx-tuner) | [NerdQAxe++ tuner](#nerdqaxe-tuner) |

Boards ship with stock ESP-Miner (Wi-Fi) firmware. Mujina talks to them
over USB through a small bridge firmware instead; the page's **Flash** tab
puts it on a board in one click, and can put stock ESP-Miner back
([Flashing boards](#flashing-boards)). Both bridge images, with their
source, are in [firmware/](firmware/).

Other Mujina hardware (Bitaxe, EmberOne00) is not in this fork.

## Requirements

- **Ubuntu 24.04** (desktop or server), x86_64 or aarch64. Other
  distributions aren't tested.
- About **6 GB** free for the build, and an internet connection.
- One or more NerdQX / NerdQAxe++ Rev 6.1 boards, each with its own power
  supply, on USB (a powered hub is fine).
- To mine solo, a synced node (or let the installer install one):
  - **Bitcoin Core** 30 or newer for IPC; any recent version over RPC.
  - **Bitcoin Cash Node**, on this machine or another one.
  - A full node needs about 750 GB (Bitcoin) or 250 GB (Bitcoin Cash);
    pruned, much less.

## Install

```bash
sudo apt-get install -y git
git clone https://github.com/Tech1087/Mujina-Custom.git
cd Mujina-Custom
sudo deploy/install.sh
```

The installer asks two things:

1. **HTTPS for the web page?** Yes is the default. Your browser warns once
   about the self-signed certificate; the installer prints its fingerprint
   so you can check it.
2. **Install a node?** Only asked if no node is found: `btc`, `bch`, `both`
   or `none` (`none` starts with a pool).

It installs the build tools, builds Mujina from the source you cloned
(10–30 minutes), creates the `mujina` user, sets up the services and the
boards' USB access, and prints the page's address and a setup code:

```
  Open https://192.0.2.10:8088/
  Setup code: ABCD-EFGH-JKMN
```

The address is this machine's address on your LAN (`192.0.2.10` above
stands for yours), so you can open the page from your phone or desktop.
On the machine itself, `https://localhost:8088/` works too.

Options (`--nodes=`, `--prune=`, `--https`, `--ui-port=`, `--yes`, …) and
exactly what the installer changes on the machine:
[docs/install.md](docs/install.md).

> The installer sets up `mujina.service`. If the machine already runs
> another Mujina under that name, back it up or use a spare machine.

## First run

1. Open the address and enter the **setup code**, then choose an admin
   password (10 characters or more).
2. **Settings → Mining source** opens with the node finder already run.
   - **Your own node**: under *Nodes on this machine*, press **Mine to
     it?**, pick how to reach Bitcoin Core (IPC, RPC or both), enter your
     payout address, press **Test**, fix anything the checklist flags, then
     **Save and mine to it**. For a Bitcoin Cash Node on another machine:
     **Enter one by hand**.
   - **A pool**: **Pool → Set up**, enter its address, your user (your
     address, for solo pools) and password, **Test**, **Save**.
3. Plug in the boards. A board on stock firmware shows on the **Flash**
   tab: flash the bridge and Mujina starts it within seconds.
4. With more than one lane on, set each board under **Which board mines
   what** (or with the Pool / BTC / BCH buttons on its card).
5. Open **Boards** and set up each board's tuner
   ([Tuning your boards](#tuning-your-boards)).

## Features

### Mining sources (lanes)

Mujina-Custom has three **lanes**, and any of them can run at the same
time:

| Lane | Mines to | How |
|---|---|---|
| **Pool** | any pool | Stratum V1 or Stratum V2 (with payout checks for SV2 solo pools) |
| **BTC** | your Bitcoin Core | IPC, RPC or both (below) |
| **BCH** | your Bitcoin Cash Node | RPC (`getblocktemplate` long-poll) |

**Each board picks its lane**: Pool, BTC or BCH, from the buttons on its
card or Settings → Mining source → *Which board mines what*. Boards you
don't set are spread over the lanes that are on.

**Changes apply live.** Change a pool, node, link or address, or move a
board, and it takes effect without a restart. A board keeps its current
work until the new source has sent some, so it never sits idle on a source
that has nothing to give.

**Fallback chain.** A board never sits idle while something set up has
work. When its lane has had no work for 2 minutes (pool down or refusing
Mujina, node down), it mines the next step that has work, and moves back
up as soon as something higher does:

- **Mining to a pool**: pool 1 → **backup pool** (pool 2) → your nodes.
- **Mining to your nodes**: the other node → pool 1 → pool 2.

Pool 2 has its own host, port, V1/V2, key, user and password, and
switching between V1 and V2 needs no restart. The backup pool and the
lanes you don't use run only while they are needed. A pool or node you
**Turn off** keeps its settings and stays in the chain as a fallback;
`MUJINA_FALLBACK=off` leaves those out. The dashboard, the Pool page and
`mujinactl check` say when boards are on a fallback, and why. Set the time
with `MUJINA_CHAIN_FAILOVER_SECS` (0 = never).

**A pool that refuses Mujina says why.** If a pool turns Mujina away (wrong
user or password, or a Stratum V2 port that doesn't take miners, such as a
job declaration port), the Pool page and `mujinactl check` show what the
pool answered, what it means and which port or setting to use. Mujina
tries it again every 5 minutes and mines the fallback meanwhile. The pool
form refuses a host that is only a number (the port in the wrong box); an
IP address, such as a pool on another machine of your network, is fine.

**Bitcoin Core: IPC, RPC or both.**

- **IPC** (Core 30+): Core pushes a new template the moment a block
  arrives. Fastest, no polling.
- **RPC**: `getblocktemplate` / `submitblock`, any recent Core, on this
  machine or another.
- **Both** (recommended where IPC works): IPC is used and RPC stands by.
  Mujina switches to RPC at once if IPC stops giving work, or if RPC sees
  a newer block for 10 s; it goes back to IPC after 60 s of health. Every
  block found over IPC is also sent over RPC, so a block is never lost to
  one link failing.

**Your payout, checked.** Each node lane needs your address, checked for
its chain and network. Bitcoin Cash takes CashAddr only
(`bitcoincash:q…`): a legacy `1…` / `3…` address is valid on both chains,
so it is refused to rule out a mix-up. Every job's coinbase is checked against it before any board
hashes it. There is **no default address**: a node lane doesn't start
until you enter yours. An optional coinbase tag puts your text in the
blocks you find.

**Found blocks** are submitted at once and a backup copy is saved in
`/var/lib/mujina/btc-solutions/` or `bch-solutions/`; saving the copy
never holds up the block.

Details: [docs/mining-sources.md](docs/mining-sources.md).

### Setting up a node from the page

No terminal needed to link a node:

- **Node finder.** Lists the Bitcoin Core and Bitcoin Cash Node instances
  on this machine (running processes, systemd services, the usual folders),
  reading each `bitcoin.conf` the way the node does. **Mine to it?** links
  one.
- **Test checklist.** Before mining to a node, Mujina checks it: running,
  synced, the right software and chain, IPC socket, RPC cookie or
  password, Mujina allowed to read them, and your address. Every line that
  fails says why and how to fix it.
- **Fixes.** Where a fix is a setting (enable IPC, let Mujina read the
  cookie, …), the page shows the **exact change as a diff**. Nothing
  changes until you confirm with your password. A backup is made first,
  the result is checked after, and anything that fails is rolled back
  automatically. Every change is listed under Settings → Security → *Node
  changes* with **Undo**.

The fixes run through a small root helper limited to these changes, with
one sudoers rule ([docs/security.md](docs/security.md#what-runs-as-root)).

### Tuning your boards

Every board has a **Tuner & settings** button on its card on the
**Boards** page. The dialog shows the tuner for that board's model, the
fans, version rolling and the manual point. Change what you want and press
**Apply**: it takes effect at once and is saved for that board (by serial),
so it comes back after a restart or a replug.

**Also apply to the other boards of this model** (bottom of the dialog)
sends the same changes to every board of that model, and makes the mode
and fan target the default for boards of that model Mujina hasn't seen yet.

What a board does the first time Mujina sees it:

| | NerdQX | NerdQAxe++ |
|---|---|---|
| Tuner | **on**, Max hashrate | **off**, at the manual point (600 MHz / 1150 mV) |
| Fans | PID, 58 °C target | PID, 55 °C target |

#### NerdQX tuner

Finds the fastest (or most efficient) clock and voltage each board can
hold, chip by chip. The four chips share one core voltage, so the tuner
moves a **base clock** for the board plus a small **trim** per chip
(−50 to +25 MHz), and judges each chip on its own hashrate and error
counters.

**To use it:** Boards → the board → **Tuner & settings** → *NerdQX tuner*:

1. **Tuner**: on. (Off runs the board at the manual point.)
2. **Mode**:
   - **Max hashrate**: raises the clock until a temperature, fan, power or
     range limit stops it.
   - **Efficiency**: holds the clock at the top of your range and walks
     the voltage down while every chip stays stable (lower J/TH).
3. **Base clock range** and **Core voltage range**: where the tuner may
   go, inside 495–1250 MHz and 1050–1375 mV. Narrow them to keep it
   conservative.
4. **Fan cap** (25–100%): the highest fan speed the tuner may cause. It
   backs the clock off rather than let the fans go past it, so this is
   your noise limit.
5. **Chip limit** (50 °C to 3 °C under the 70 °C shutoff): it backs off
   above this on the hottest chip. Keep it a few degrees above the fan
   target, or the fans hold the chips at the limit and nothing can climb.
6. **Power cap** (30–240 W input).
7. **Apply**.

**What to expect.** One change at a time, then 60 s to settle and 120 s
to measure, so a step about every 3 minutes. After three stable windows in
a row the point is **proven**, saved, and restored on the next start. The
board card shows the tuner's phase, what is holding it back (temperature,
fans, power, range), each chip's ratio and error share, and its recent
decisions.

If the board's hashrate falls under 85% of expected, the tuner goes back to
the last proven point and pauses 30 minutes; a second time within 2 hours
turns it off and restores the manual point.

**Learned point → Forget it** clears the proven point, so the next climb
starts from where the board runs now.

Details: [docs/boards.md](docs/boards.md#the-auto-tuner).

#### NerdQAxe++ tuner

Holds the chips at a **temperature you choose**, moving the clock and the
core voltage one notch at a time, and adds voltage only where the chips
show they need it.

**To use it:** Boards → the board → **Tuner & settings** → *NerdQAxe++
tuner*:

1. **Tuner**: on. (New boards start with it off.)
2. **Mode**:
   - **Performance**: walks the clock up until the chips reach the target
     temperature.
   - **Efficiency**: walks the clock down for the best J/TH.
3. **Target chip temperature**: 45–66 °C (65 by default). Set the fan
   target under it (the dialog warns if it isn't), or the fans hold the
   chips at the target and the tuner has no room to climb.
4. Optional limits:
   - **Clock range** (inside 400–800 MHz) and **Voltage range** (inside
     1050–1250 mV).
   - **Regulator (VRM) limits**: step down when the regulator averages
     this (65 °C) or reads this once (68 °C). They can only be lowered.
   - **Regulator current limit** (40–90 A).
5. **Apply**.

**What to expect.** The first decision comes about 5 minutes after the
board appears, then one every 5 minutes: one 12 MHz notch up or down, or
10 mV. It holds within a few degrees of the target (3 °C under to 2 °C
over). A clock it held three
decisions in a row is saved and restored on the next start. A hashrate
drop of 20% reverts to the last good point and pauses 30 minutes.

**Default limits** puts the ranges and regulator limits back. **Forget
learned clock** drops what it learned; it settles 60 s and climbs again
from where the board is.

Details: [docs/nerdqaxe-tuner.md](docs/nerdqaxe-tuner.md).

#### Fans, version rolling and the manual point

These are in the same dialog, for both models:

- **ASIC fan**: **PID** holds a target temperature (40–75 °C) on the
  hottest chip (and the regulator, while the regulator fan is linked), or
  **Manual** runs a fixed speed (10–100%).
- **Regulator fan**: **Linked** (the default) runs at the ASIC fan's
  speed; **PID** holds its own target on the regulator's temperature;
  **Manual** a fixed speed.
- **Version rolling**: **Follow clock** (the default) scales each chip's
  rolling rate with its clock as the tuner moves it; or one fixed
  frequency for all chips.
- **Manual point**: the clock and core voltage the board runs while its
  tuner is off, with the firmware's **Default** and **Eco** presets.

Defaults for boards not seen yet can also be set in
`/etc/mujina/mujina.env`: `MUJINA_TUNER_MODE` (NerdQX: `hashrate`,
`efficiency`, `off`), `MUJINA_THERMAL_TUNE` (NerdQAxe++: `performance`,
`efficiency`, or unset for off), `MUJINA_THERMAL_TARGET_C`,
`MUJINA_FAN_TARGET_C`. A board's saved settings always win.

### Board safety

These run whatever the tuner does:

- **Overheat shutoff.** A chip or the regulator above 70 °C latches the
  board off: chips in reset, rails off, fans at 100%. It stays off until
  Mujina is restarted, so someone looks first. The latch needs two readings
  in a row, and chip readings count only while the rail is up, so there is
  no false trip at boot.
- **Regulator limits.** Both tuners keep the core current under the
  regulator's trip and back off on regulator temperature. Regulator faults
  are read every 2 s and shown on the board's card.
- **Fans to 100% when Mujina stops** (restart, shutdown, crash): the
  bridge firmware drops the rails and runs the fans at full if it hears
  nothing for 15 s, or the USB goes away.
- **A board that fails to start is tried again** (after 5, 10, 20 s, then
  every 30 s) while it stays plugged in.
- **Watchdog.** A timer restarts Mujina if it is running but the boards
  have stopped hashing for 10 minutes (not while paused, without work, or
  latched after an overheat).

### Flashing boards

The **Flash** tab lists the boards on USB and what firmware they run.

- **Stock → bridge** (to mine with Mujina): one click. The image is
  written and verified, the board restarts, and Mujina starts it.
- **Bridge → stock** (back to ESP-Miner on Wi-Fi): Mujina parks the board
  and lets go of it, then writes the image. Older bridge builds need you to
  **hold BOOT while you plug the USB in**; the page tells you when.
- Images: the two bundled bridges, **official stock releases** downloaded
  from GitHub on request, or your own upload. Every image is checked (an
  ESP32-S3 image with a partition table; bundled ones against their
  `SHA256SUMS`), and only goes on the board it is for.

A failed write is safe to try again the same way.

### The web page

Served by Mujina itself on port 8088 (HTTPS); works on a phone.

| Page | What it shows |
|---|---|
| **Dashboard** | hashrate, efficiency, power, hottest chip and shares as gauges; hashrate history; a card per chain (height, blocks found, best share, solo odds, network difficulty); a row per board |
| **Boards** | per board: hashrate (1 min to 1 day), clock, voltage, power, temperatures, fans, errors, tuner state and decisions; a tile per chip; charts; **Tuner & settings**; Pool / BTC / BCH buttons |
| **Bitcoin**, **Bitcoin Cash** | your node: sync, height, peers, mempool, fees, disk, recent blocks and who mined them, chain tips; what Mujina is doing on that chain (shares, best, odds, found blocks); peer-guard's record |
| **Pool** | the pool, its difficulty, shares and the pool's answers |
| **System** | CPU, memory, temperatures, disks, services (read only) |
| **Logs** | Mujina's log and the nodes' logs, live; **Download debug bundle** |
| **Flash** | flash boards (above) |
| **Settings** | mining sources and node finder, which board mines what, password and API tokens, node changes with Undo, pause / restart, `mujina.env` |

Details: [docs/web-ui.md](docs/web-ui.md).

### Security

- **Setup code, then a password.** Until an admin password is set, nothing
  can be changed. Anyone on your LAN can *view* the page (so a phone can
  watch it); every *change* needs a login. `MUJINA_UI_VIEW_NEEDS_LOGIN=1`
  closes viewing too.
- **The password again** before any node change or password change, if it
  was last entered more than 5 minutes ago.
- Passwords stored as Argon2id hashes; sessions with CSRF tokens; a pause
  after 5 wrong tries; pool and RPC passwords never sent to the page.
- **LAN only**: requests from outside private address ranges are refused.
  Don't forward the port on your router.
- **HTTPS** by default with a self-signed certificate (or your own).
- **API tokens** for scripts: read-only or admin.
- **Least privilege**: Mujina runs as the `mujina` user, never as root.
- **Verified downloads**: Bitcoin Core and Bitcoin Cash Node releases are
  checked against their signed checksums before install.

Details: [docs/security.md](docs/security.md).

### peer-guard: protect your nodes

If your node accepts incoming peers (an open port 8333), many of the
connections are not real nodes: crawlers mapping the network,
surveillance nodes logging where transactions first appear, and nodes of
other chains on the same port. They take connection slots your real peers
could use and learn about your node. **peer-guard** finds and bans them
through each node's own ban list.

It is **optional and off by default**: mining doesn't need it, and a node
that doesn't accept incoming peers doesn't need it either.

```bash
sudo mujinactl peer-guard on       # install and start; runs every 5 minutes
sudo mujinactl peer-guard status   # what it has banned and why
sudo mujinactl peer-guard off      # stop (its record is kept)
```

Every 5 minutes it reads the nodes Mujina mines to and bans:

| Bans | For |
|---|---|
| peers the node itself dropped for misbehaving (invalid blocks, protocol abuse) | 7 days |
| other chains' nodes (eCash, BSV, …) | 30 days |
| addresses from published surveillance ranges | 1 year |
| incoming peers that never send a header, block or transaction, or only take data | 1 day |
| one address with many connections, or many addresses of one subnet at once | 1 day |
| one address reconnecting over and over | 1 day |
| a subnet with 3 or more banned addresses in 30 days | 30 days |

Repeat offenders get bans four times longer each time, up to a year. It
also drops automatic outgoing peers stuck far behind the chain so the node
finds a better one.

**It never bans** private and local addresses, **this machine's own
networks** (read from its interfaces each run, so your LAN is safe without
any setting), the node's good peers, or anything you list in `never_ban`.
With `ufw` on, banned subnets are also blocked at the firewall on the
node's peer port for as long as the ban lasts.

The **Peers** card on the Bitcoin and Bitcoin Cash pages shows its record.
Each rule can be turned off, and any ban can be lifted:
[docs/peer-guard.md](docs/peer-guard.md).

### Scripts, API and command line

- **REST API** under `/api/v0/` on the page's port (with an API token), and
  on `127.0.0.1:7785` for this machine only. Browse it at `/swagger-ui`.
  Everything on the page, tuners included, can be read and set through it.
- **`mujina-cli status`** prints the miner's state
  (`/opt/mujina/current/bin/mujina-cli`).
- **`mujinactl`** runs the install: health check, updates, nodes, password,
  HTTPS, peer-guard ([Day to day](#day-to-day)).

Details: [docs/api.md](docs/api.md).

## Day to day

| Command | What it does |
|---|---|
| `mujinactl check` | health check; every failing line says how to fix it |
| `mujinactl logs` | follow Mujina's log |
| `mujinactl version` | the running build |
| `sudo mujinactl setup-code` | the setup code again (until a password is set) |
| `sudo mujinactl reset-password` | forgot the password: makes a new setup code |
| `sudo mujinactl https on\|off` | HTTPS for the page |
| `sudo mujinactl install-nodes --btc --bch [--prune=MB]` | install a node later |
| `sudo mujinactl peer-guard on\|off\|status` | [peer-guard](#peer-guard-protect-your-nodes) |
| `sudo mujinactl uninstall [--purge]` | remove Mujina (never the nodes or their data) |

## Updating

```bash
sudo mujinactl update --check   # list new commits
sudo mujinactl update           # build, switch, restart; rolls back if it doesn't come up
sudo mujinactl update-nodes     # newer verified Core / BCHN, for nodes mujinactl installed
```

The last three builds are kept in `/opt/mujina/releases`. Your settings,
tuner points and records are not touched by an update.

## Network: ports and outside connections

| Port | What | Reachable from |
|---|---|---|
| 8088 | web page and API (HTTPS) | your LAN only |
| 7785 | local API, for `mujina-cli` and the watchdog | this machine only |

Mujina makes no telemetry or analytics calls. The only outside
connections are the ones you set up (your pool, a remote node) and:

- the BTC price from mempool.space every 5 minutes, for the dashboard
  (Settings → Controls turns it off, or `MUJINA_UI_PRICE=0`);
- GitHub's release list, only when you look for stock firmware on the
  Flash page;
- the installer and `mujinactl update` / `update-nodes`: Ubuntu packages,
  the Rust toolchain, this repository, and the node releases.

## Where things are kept

| | |
|---|---|
| `/etc/mujina/mujina.env` | settings (also edited from Settings on the page) |
| `/var/lib/mujina/` | state: tuner points, page history, login, found-block backups, node-change backups, firmware images, peer-guard's record |
| `/opt/mujina/` | the builds (`current` and the last three) |
| `journalctl -u mujina` | Mujina's log |

## Troubleshooting and FAQ

- **Start with** `mujinactl check`, then `journalctl -u mujina -n 100`.
- **No boards**: `lsusb | grep -E 'c0de|303a'` should list them. A board on
  stock firmware shows as `303a:1001`: flash it from the **Flash** tab.
  Check each board has its own power.
- **A lane has no work**: Settings → Mining source → **Test** on that node;
  the checklist names the problem and its fix. A node still syncing gives
  no work until it is done.
- **Can't reach the page**: check the address with `mujinactl check`, and
  if `ufw` is on, allow it from your LAN
  (`sudo ufw allow from 192.0.2.0/24 to any port 8088 proto tcp`, with
  your LAN's range).
- **Forgot the password**: `sudo mujinactl reset-password`.
- **The tuner isn't climbing**: the board card says what holds it back.
  Usually the fans: on a NerdQX, a fan target too close to the chip limit;
  on a NerdQAxe++, a fan target at or above the tuner's target.
- **A board shut itself off**: the overheat latch. Find out why (airflow,
  fan, limits), then restart Mujina (Settings → Controls → Restart).
- **Can I set the clock by hand?** Turn the board's tuner off, then set
  the manual point in the same dialog.
- **How likely is a block?** The dashboard shows your odds per chain.
  Solo mining with a few boards is a lottery: most days nothing; a found
  block pays the full reward to your address.
- **Asking for help**: Logs → **Download debug bundle** collects
  everything needed, with passwords hidden.

More in [docs/install.md](docs/install.md#troubleshooting).

## Compared with upstream Mujina

Upstream Mujina is a young, general project: it runs a Bitaxe Gamma, a
CPU backend and (landing) the EmberOne00, mines to a Stratum V1 pool, and
is configured with environment variables, with a REST API on localhost.
This fork builds a complete setup for NerdQX / NerdQAxe++ boards on top of
it.

**Added**

- NerdQX and NerdQAxe++ Rev 6.1 support over USB, with each board's
  firmware profile: limits, presets, fan control, per-chip readings.
- An auto-tuner for each model; fan modes; version rolling; settings saved
  per board.
- Board safety: overheat latch, fans to 100% when Mujina stops, start
  retries, watchdog.
- Solo mining to your own Bitcoin Core (IPC, RPC or both) and Bitcoin Cash
  Node, with payout checks and block backups.
- A backup pool and a fallback chain: pool 1 → pool 2 → your nodes, or
  your nodes → the pools, back up the chain as soon as something higher
  has work.
- Stratum V2 pools.
- Lanes: pool, BTC and BCH at once, per-board choice, live switching,
  fallback.
- The web page, with the node finder, test checklist and confirmed fixes.
- Login, HTTPS, CSRF protection, API tokens, LAN-only access.
- Flashing boards from the browser.
- The installer and `mujinactl`; verified node installs and updates.
- peer-guard.

**Changed**

- Settings are made on the page (saved in `/etc/mujina/mujina.env` and the
  state folder) rather than only with environment variables.
- The API also serves the page on the LAN, behind the login; the local
  API on `127.0.0.1:7785` is as upstream.
- Jobs go to the chips every 500 ms, as the boards' own firmware does.

**Removed**

- Bitaxe Gamma and EmberOne00 support, and the CPU miner as a board (its
  hasher drives the simulated boards used for testing without hardware).

**Kept from upstream**: the core (scheduler, job sources, BM13xx chip
driver, Stratum V1 client, REST API, `mujina-cli`, TUI), the project
files (CI, audit, contributing and style guides) and the license.
Upstream fixes after the split are taken as listed in
[docs/upstream.md](docs/upstream.md).

Every change, explained: [CHANGES.md](CHANGES.md).

## Documentation

| | |
|---|---|
| [Install](docs/install.md) | requirements, the installer, `mujinactl`, nodes, firewall, updates, uninstall |
| [Mining sources](docs/mining-sources.md) | lanes, node finder, checklist and fixes, Core IPC/RPC/both, BCH, pools, live swapping, settings |
| [Boards](docs/boards.md) | NerdQX / NerdQAxe++, the NerdQX tuner, fans, version rolling |
| [NerdQAxe++ tuner](docs/nerdqaxe-tuner.md) | how the NerdQAxe++ tuner decides |
| [Web UI](docs/web-ui.md) | every page, and flashing |
| [Security](docs/security.md) | login, tokens, HTTPS, what runs as root |
| [peer-guard](docs/peer-guard.md) | rules, record, unbanning |
| [Stratum V2](docs/stratum-v2.md) | SV2 pools and payout checks |
| [Building](docs/building.md) | building from source, simulated boards (no hardware), tests |
| [API](docs/api.md), [Architecture](docs/architecture.md) | for developers |
| [Upstream](docs/upstream.md) | upstream commits taken and skipped |
| [CHANGES.md](CHANGES.md) | everything this fork adds and changes |

## Before you mine

- **Overclocking has risks.** Higher clocks and voltages mean more heat
  and wear. The tuners stay inside each board's firmware limits and the
  safety latches always run, but you are responsible for your hardware,
  its cooling and its power supply. Flashing a board may affect its
  warranty.
- **Mining at home**: watch the power draw on your circuits, keep boards
  where air moves, and don't leave a new setup unattended until you have
  seen it run.
- **This software is provided as is, without warranty** (see the
  license).

## Support

If Mujina-Custom is useful to you, donations help keep it maintained:

**BTC:** `bc1q8t24zyc6rxspszjxnkkez80r5w4mztxhx49m9tvdglzfhejg69rsn4c4qe`

Bugs and questions: [open an issue](https://github.com/Tech1087/Mujina-Custom/issues).
Please attach the debug bundle (Logs → Download debug bundle). It hides
passwords, but it does show your payout addresses and your nodes' peers,
so look it over first.

Changes for Mujina itself belong upstream; issues and pull requests about
this fork go here.

Mujina is the work of the [256 Foundation](https://github.com/256foundation)
and its contributors; please support them too.

## License

GNU General Public License v3.0 or later, as upstream. See
[LICENSE](LICENSE). Copyright of upstream Mujina belongs to its authors;
this fork's changes are under the same license.
