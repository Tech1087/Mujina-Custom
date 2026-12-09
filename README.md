# Mujina-Custom

Open-source mining software for **NerdQX** and **NerdQAxe++ Rev 6.1**
boards over USB: mine to a pool, or solo to your own Bitcoin Core and
Bitcoin Cash Node, with each board on the source you pick, from one web
page.

> **This is a fork** of [256foundation/mujina](https://github.com/256foundation/mujina),
> the 256 Foundation's open-source mining firmware, by its authors and
> contributors. It adds the board support, tuners, node mining, web page
> and installer below. It is not an official 256 Foundation release; for
> Mujina itself, and the hardware it supports (Bitaxe, EmberOne00), go
> upstream. What this fork takes from upstream, and what it doesn't:
> [docs/upstream.md](docs/upstream.md).

## What it adds

- **Boards**: NerdQX and NerdQAxe++ Rev 6.1 on the raw bridge firmware,
  one or both, each with its own tuner (NerdQX: a port of the NerdQX 1.1.1
  firmware tuner; NerdQAxe++: the thermal tuner) and the firmware's default
  settings. Per-chip clocks, temperatures, hashrate and error rate;
  regulator fan Linked / PID / Manual; fans to 100% when Mujina stops;
  boards retried until they start; a **Flash** tab to put the raw firmware
  on (or stock ESP-Miner back). [docs/boards.md](docs/boards.md)
- **Mining sources, all at once**: a pool (Stratum V1 or V2), Bitcoin Core
  (IPC, RPC, or both with automatic failover) and Bitcoin Cash Node (local
  or remote). Pick Pool / BTC / BCH per board; changes apply live, and
  boards keep their old work until the new source has some.
  [docs/mining-sources.md](docs/mining-sources.md)
- **Node finder and checklist**: finds the nodes on the machine, tests one
  before mining to it, and offers fixes, each shown as an exact diff and
  confirmed with your password, with backup and rollback.
- **Web page** served by the miner itself, desktop and phone: dashboard,
  boards and every chip, nodes, pool, logs and a debug bundle, settings.
  [docs/web-ui.md](docs/web-ui.md)
- **Security**: a setup code on first run, an admin password for every
  change, CSRF protection, API tokens, LAN-only, HTTPS.
  [docs/security.md](docs/security.md)
- **Installer and `mujinactl`**: builds from source, installs verified
  Bitcoin Core / Bitcoin Cash Node if you want them, health check, updates
  with rollback. It changes no system tuning settings.
  [docs/install.md](docs/install.md)
- **peer-guard** (optional) keeps bad peers off your nodes.
  [docs/peer-guard.md](docs/peer-guard.md)

The full list: [CHANGES.md](CHANGES.md).

## Install

On Ubuntu 24.04:

```bash
sudo apt-get install -y git
git clone https://github.com/Tech1087/Mujina-Custom.git
cd Mujina-Custom
sudo deploy/install.sh
```

Then open the address it prints, enter the setup code, set a password,
and pick a mining source. Everything else: [docs/install.md](docs/install.md).

There is no default payout address: Mujina doesn't mine to a node until
you enter your own address for that chain.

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
| [Building](docs/building.md) | building from source, simulated boards, tests |
| [API](docs/api.md), [Architecture](docs/architecture.md) | for developers |
| [Upstream](docs/upstream.md) | upstream commits taken and skipped |

## Support the work

BTC: `bc1q8t24zyc6rxspszjxnkkez80r5w4mztxhx49m9tvdglzfhejg69rsn4c4qe`

Mujina itself is the [256 Foundation](https://github.com/256foundation)'s
work; support them too.

## License

GNU General Public License v3.0 or later, as upstream. See
[LICENSE](LICENSE). Copyright of upstream Mujina belongs to its authors;
this fork's changes are under the same license.
