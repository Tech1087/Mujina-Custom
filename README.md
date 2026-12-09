# Mujina-Custom

Open-source mining software for **NerdQX** and **NerdQAxe++ Rev 6.1**
boards over USB. Mine to a pool, or solo to your own **Bitcoin Core** and
**Bitcoin Cash Node**, with each board on the source you pick, all from
one web page on your phone or desktop.

> **This is a fork** of [256foundation/mujina](https://github.com/256foundation/mujina),
> the 256 Foundation's open-source mining firmware, by its authors and
> contributors. It adds the board support, tuners, node mining, web page
> and installer described below. It is not an official 256 Foundation
> release; for Mujina itself, and the hardware it supports (Bitaxe,
> EmberOne00), go upstream. Which upstream changes this fork takes and
> which it doesn't: [docs/upstream.md](docs/upstream.md).

- [Features](#features)
- [Requirements](#requirements)
- [Install](#install)
- [First run](#first-run)
- [Day to day](#day-to-day)
- [Updating](#updating)
- [Troubleshooting](#troubleshooting)
- [What's changed](#whats-changed)
- [Documentation](#documentation)
- [Support](#support)
- [License](#license)

## Features

**Boards**
- NerdQX and NerdQAxe++ Rev 6.1 on the raw USB bridge firmware, one board
  or several, each started with its firmware's default settings.
- Each model runs its own tuner: a port of the **NerdQX 1.1.1 firmware
  tuner** for the NerdQX, and the **thermal tuner** for the NerdQAxe++.
- Per-chip clocks, temperatures, hashrate and error rate on the Boards page.
- Regulator fan **Linked**, **PID** or **Manual**; fans go to 100% whenever
  Mujina stops.
- No false overheat at boot; a board that fails to start is tried again
  until it does.
- A **Flash** tab puts the raw bridge firmware on a board (or stock
  ESP-Miner back), from the browser.

**Mining sources** ([docs/mining-sources.md](docs/mining-sources.md))
- Three lanes that can run at once: a **pool** (Stratum V1 or V2), your
  own **Bitcoin Core**, your own **Bitcoin Cash Node** (this machine or
  another one).
- Pick **Pool / BTC / BCH per board**; changes apply live, without a
  restart. Boards keep their old work until the new source has some.
- Bitcoin Core over **IPC**, **RPC** or **both**: with both, IPC is used
  and RPC stands by, switching at once if IPC stops, and every block found
  over IPC is also sent over RPC.
- A board whose node goes down is lent to another lane until it's back.
- 100% of every block you find on your own node goes to your address.
  There is **no default address**: a node lane doesn't start until you
  enter yours.

**Setup without a terminal**
- A **node finder** shows the Bitcoin nodes on the machine; **Mine to it?**
  links one.
- A **test checklist** checks a node before mining to it (running,
  synced, right software and chain, IPC, cookie, address), and every line
  that fails says how to fix it.
- **Fixes** are shown as the exact change (a diff) and made only after you
  confirm with your password: backup first, checked after, rolled back
  automatically if anything fails, and undoable later.

**Web page** ([docs/web-ui.md](docs/web-ui.md))
- Dashboard, boards and every chip, Bitcoin and Bitcoin Cash (node, work,
  shares, odds, blocks found), pool, system, logs, a debug bundle, Flash,
  settings. Works on a phone.

**Security** ([docs/security.md](docs/security.md))
- One-time setup code, then an admin password for every change; the
  password again before any node change.
- CSRF protection, API tokens for scripts, LAN-only by default, HTTPS with
  a self-signed certificate from the installer.

**Installer and `mujinactl`** ([docs/install.md](docs/install.md))
- Builds from source; Mujina runs as its own `mujina` user.
- Optionally installs **Bitcoin Core** and/or **Bitcoin Cash Node**, each
  checked against its release signatures.
- Health check, updates with automatic rollback, password reset, HTTPS,
  uninstall.
- Changes no system tuning settings: no CPU, power, network or kernel
  tweaks. It only sets up the boards' USB (serial access, no autosuspend).

**Optional: peer-guard** keeps bad peers off your nodes
([docs/peer-guard.md](docs/peer-guard.md)).

## Requirements

- **Ubuntu 24.04** (desktop or server), x86_64 or aarch64. Other
  distributions aren't tested.
- About **6 GB** free for the build; an internet connection.
- NerdQX and/or NerdQAxe++ Rev 6.1 boards on USB. A board still on stock
  ESP-Miner can be switched from the web page's **Flash** tab.
- To mine solo: Bitcoin Core (30 or newer for IPC; any recent version over
  RPC) and/or Bitcoin Cash Node, synced. The installer can install them;
  a full node needs about 750 GB (Bitcoin) or 250 GB (Bitcoin Cash), or
  much less pruned.

## Install

```bash
sudo apt-get install -y git
git clone https://github.com/Tech1087/Mujina-Custom.git
cd Mujina-Custom
sudo deploy/install.sh
```

The installer asks:

1. **HTTPS for the web page?** Yes is the default. Your browser warns once
   about the self-signed certificate; the installer prints its fingerprint
   so you can check it.
2. **Install a node?** Only if none is found: `btc`, `bch`, `both` or
   `none` (`none` starts with a pool).

The build takes 10–30 minutes. At the end it prints the page's address
and a setup code:

```
  Open https://192.0.2.10:8088/
  Setup code: ABCD-EFGH-JKMN
```

Options (`--nodes=`, `--prune=`, `--https`, `--ui-port=`, `--yes`, ...) and
exactly what the installer changes on the machine:
[docs/install.md](docs/install.md).

## First run

1. Open the address and enter the **setup code**, then choose an admin
   password (10 characters or more).
2. **Settings → Mining source** opens with the node finder already run.
   - **Your own node**: under *Nodes on this machine*, press **Mine to
     it?**, pick how to reach Bitcoin Core (IPC, RPC or both), enter your
     address, press **Test**, fix anything the checklist flags, then
     **Save and mine to it**. A Bitcoin Cash Node on another machine:
     **Enter one by hand**.
   - **A pool**: **Pool → Set up**, enter its address, your user (an
     address for solo pools) and password, **Test**, **Save**.
3. Plug in the boards. With more than one lane, set each board under
   **Which board mines what**.

## Day to day

| | |
|---|---|
| `mujinactl check` | health check; every failing line says how to fix it |
| `mujinactl logs` | follow Mujina's log |
| `sudo mujinactl setup-code` | the setup code again (until a password is set) |
| `sudo mujinactl reset-password` | forgot the password: makes a new setup code |
| `sudo mujinactl https on\|off` | HTTPS for the page |
| `sudo mujinactl install-nodes --btc --bch` | install a node later |
| `sudo mujinactl peer-guard on\|off\|status` | optional peer protection |
| `sudo mujinactl uninstall` | remove Mujina (never the nodes or their data) |

The web page's **Logs → Download debug bundle** collects everything
needed to ask for help, with passwords hidden.

## Updating

```bash
sudo mujinactl update --check   # list new commits
sudo mujinactl update           # build, switch, restart; rolls back if it doesn't come up
sudo mujinactl update-nodes     # newer verified Core / BCHN releases, for nodes mujinactl installed
```

## Troubleshooting

- Start with `mujinactl check`, then `journalctl -u mujina -n 100`.
- **No boards**: `lsusb | grep -E 'c0de|303a'` should list them. A board on
  stock firmware shows as `303a:1001`: flash it from the **Flash** tab.
- **A lane has no work**: Settings → Mining source → **Test** on that node;
  the checklist names the problem and its fix.
- **Can't reach the page**: check the port with `mujinactl check`, and
  allow it from your LAN if `ufw` is on
  (`sudo ufw allow from 192.0.2.0/24 to any port 8088 proto tcp`, with
  your LAN's range).

More in [docs/install.md](docs/install.md#troubleshooting).

## What's changed

Compared with upstream Mujina, this fork adds the NerdQX / NerdQAxe++
driver and tuners, node mining (Bitcoin Core IPC/RPC, Bitcoin Cash Node),
lanes with per-board choice and live switching, the web page, the node
finder and fixes, login and HTTPS, and the installer. Every change is
listed and explained in [CHANGES.md](CHANGES.md); upstream commits taken
and skipped are in [docs/upstream.md](docs/upstream.md).

## Documentation

| | |
|---|---|
| [Install](docs/install.md) | requirements, the installer, `mujinactl`, nodes, updates, uninstall |
| [Mining sources](docs/mining-sources.md) | lanes, node finder, checklist and fixes, Core IPC/RPC/both, BCH, pools, live swapping |
| [Security](docs/security.md) | login, tokens, HTTPS, what runs as root |
| [Web UI](docs/web-ui.md) | every page |
| [Boards](docs/boards.md) | NerdQX / NerdQAxe++, NerdQX tuner, fans, version rolling |
| [NerdQAxe++ tuner](docs/nerdqaxe-tuner.md) | the thermal tuner |
| [Stratum V2](docs/stratum-v2.md) | SV2 pools and payout checks |
| [peer-guard](docs/peer-guard.md) | optional node peer protection |
| [Building](docs/building.md) | building from source, simulated boards (no hardware), tests |
| [API](docs/api.md), [Architecture](docs/architecture.md) | for developers |
| [Upstream](docs/upstream.md) | upstream commits taken and skipped |

## Support

If Mujina-Custom is useful to you, donations help keep it maintained:

**BTC:** `bc1q8t24zyc6rxspszjxnkkez80r5w4mztxhx49m9tvdglzfhejg69rsn4c4qe`

Bugs and questions: [open an issue](https://github.com/Tech1087/Mujina-Custom/issues).
Please attach the debug bundle (Logs → Download debug bundle). It hides
passwords, but it does show your payout addresses and your nodes' peers.

Mujina itself is the work of the [256 Foundation](https://github.com/256foundation)
and its contributors; please support them too.

## License

GNU General Public License v3.0 or later, as upstream. See
[LICENSE](LICENSE). Copyright of upstream Mujina belongs to its authors;
this fork's changes are under the same license.
