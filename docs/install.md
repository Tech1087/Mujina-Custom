# Installing Mujina

Tested on **Ubuntu 24.04** (desktop), x86_64. Ubuntu 24.04 Server and
aarch64 should work the same way. Other distributions are not tested; the
installer refuses them unless you pass `--allow-other-os`.

## What you need

- Ubuntu 24.04 with `sudo`, and an internet connection.
- About 6 GB free under `/opt` for the build (Mujina is built from source).
- NerdQX and/or NerdQAxe++ Rev 6.1 boards running the raw bridge firmware
  (`nerdqx-raw` / `nerdqaxe-raw`), on USB. A board still on stock ESP-Miner
  can be switched from the web page's **Flash** tab after installing.
- To mine to your own node: Bitcoin Core (30 or newer for IPC; any recent
  version over RPC) and/or Bitcoin Cash Node. The installer can install
  them for you. Without a node, Mujina mines to a pool.

## Install

```bash
sudo apt-get install -y git
git clone https://github.com/Tech1087/Mujina-Custom.git
cd Mujina-Custom
sudo deploy/install.sh
```

It asks two things:

1. **HTTPS for the web page?** (default yes). It makes a self-signed
   certificate for this machine's name and LAN address; your browser warns
   the first time. The installer prints the certificate's fingerprint so you
   can check it is this machine before accepting.
2. **Install a node?** Only when no Bitcoin node is found on the machine:
   `btc` (Bitcoin Core), `bch` (Bitcoin Cash Node), `both`, or `none`.
   With `none`, Mujina starts with the pool form.

The build takes 10–30 minutes. At the end it prints the page's address and a
**setup code**:

```
  Open https://192.0.2.10:8088/
  Setup code: ABCD-EFGH-JKMN   (again: sudo mujinactl setup-code)
```

Open the page, enter the code and choose an admin password (10 characters
or more). Then **Settings → Mining source** opens with the node finder
already run: pick a node (**Mine to it?**) and enter your payout address,
or enter a pool. Plug the boards in at any time.

### Options

| Option | Meaning |
|---|---|
| `--nodes=btc\|bch\|both\|none` | answer the node question up front |
| `--prune=MB\|full` | for nodes it installs (asks otherwise; offers `full` when the disk has room) |
| `--https` / `--no-https` | answer the HTTPS question up front |
| `--ui-port=PORT` | web page port (default 8088, or the next free one) |
| `--test` | run the test suite after building |
| `--yes` | take the defaults without asking (`--nodes=none` unless given) |
| `--allow-other-os` | try on something other than Ubuntu 24.04 |

## What the installer changes

Only these. `mujinactl uninstall` removes all of them except the apt
packages, which other software may use too.

| What | Where |
|---|---|
| Build packages | `build-essential pkg-config libudev-dev libssl-dev capnproto libcapnp-dev libatomic1 git curl ca-certificates gnupg python3 openssl sudo iproute2` |
| A private Rust toolchain (rustup-init checked against its published SHA-256) | `/opt/mujina/rust` (on nobody's PATH) |
| The source, the build, the releases | `/opt/mujina/src`, `/opt/mujina/target`, `/opt/mujina/releases/<version>-<commit>/`, with `/opt/mujina/current` pointing at the one in use |
| A system user `mujina`, in groups `dialout` (the boards' serial ports) and `systemd-journal` (the Logs page) | |
| Settings | `/etc/mujina/mujina.env` (mode 0600), `/etc/mujina/tls/` |
| Records | `/var/lib/mujina` (tuner state, history, setup code, auth, solutions, backups) |
| A udev rule for the boards | `/etc/udev/rules.d/60-mujina-boards.rules` |
| The node helper and its one sudoers rule | `/usr/local/libexec/mujina/mujina-node-helper`, `/etc/sudoers.d/mujina` |
| Services | `mujina.service`, `mujina-watchdog.service` + `.timer` |
| The `mujinactl` command | `/usr/local/bin/mujinactl` |

It changes **no** kernel, power, network or CPU setting: no sysctl, no CPU
governor or power profile, no C-states, ASPM or SATA power settings, no
swap. The udev rule touches only the boards' own USB devices:

- `c0de:caf1` (NerdQAxe++ raw), `c0de:caf2` (NerdQX raw) and `303a:1001`
  (ESP32-S3 on stock firmware or in its bootloader, for the Flash tab);
- USB autosuspend off for those devices (`power/control=on`), so a board's
  serial link never sleeps;
- their serial ports in group `dialout`, mode 0660;
- `ID_MM_DEVICE_IGNORE=1`, so ModemManager doesn't probe them as modems.

### Nodes it installs

Only when you ask (`--nodes`, the question, or `mujinactl install-nodes`):

- **Bitcoin Core**: the newest final release from bitcoincore.org.
  `SHA256SUMS` must carry good signatures from at least 2 of the Guix
  builders' keys (fanquake, achow101, glozow, guggero, willcl-ark, Sjors),
  and the tarball must match it. Installed to `/opt/bitcoin-core/<version>`,
  run as user `bitcoin` from `/var/lib/bitcoind` by `bitcoind.service`.
- **Bitcoin Cash Node**: the newest release. Its tarball's SHA-256 must be
  in the clear-signed checksum lists of at least 2 distinct release signers
  whose keys are in the project's key list. Installed to
  `/opt/bchn/<version>`, run as user `bchn` from `/var/lib/bchn` by
  `bchn.service`.

Their `bitcoin.conf` is small: `server=1`, RPC on 127.0.0.1, free ports
(the defaults 8332/8333 when free, else the next free pair), `ipcbind=unix`
(Core), `rpccookieperms=group`, `disablewallet=1`, and `prune=` if you chose
it. Their units make the cookie and IPC socket readable by their group
after each start, and Mujina's user joins that group. Everything else is
each node's own default. A node takes from hours to days to sync; Mujina
starts mining to it once it is synced (the Bitcoin page shows the
progress).

Nodes you already run are never changed by the installer; link them in the
page, where any change they need is shown and confirmed first.

## After installing: `mujinactl`

| Command | What it does |
|---|---|
| `mujinactl check` | health check: service, API, page, password, boards' USB, helper, nodes, disk; every failing line says how to fix it |
| `sudo mujinactl update` | fetch new commits of the fork, build, switch, restart; back to the previous build if the new one does not come up |
| `sudo mujinactl update --check` | only list the new commits |
| `sudo mujinactl update --branch=NAME` | follow another branch from now on |
| `sudo mujinactl update-nodes` | newer verified releases for nodes `mujinactl` installed; back to the old one if the new one does not start |
| `sudo mujinactl install-nodes --btc --bch [--prune=MB\|full]` | install nodes later |
| `sudo mujinactl setup-code` | the page's setup code (until a password is set) |
| `sudo mujinactl reset-password` | forget the admin password (API tokens stay) and print a new setup code |
| `sudo mujinactl https on\|off` | HTTPS for the page |
| `sudo mujinactl peer-guard on\|off\|status` | see [peer-guard.md](peer-guard.md) |
| `mujinactl logs` | follow Mujina's log |
| `sudo mujinactl uninstall [--purge]` | remove Mujina; `--purge` also its settings and records. Nodes and their data are never removed |
| `mujinactl version` | the running build |

Updates keep the last three builds in `/opt/mujina/releases`.

## Firewall

If `ufw` is on, allow the page from your LAN only:

```bash
sudo ufw allow from 192.0.2.0/24 to any port 8088 proto tcp   # your LAN's range
```

The page also refuses requests from outside private address ranges on its
own (see [security.md](security.md)).

## Troubleshooting

- `mujinactl check` first.
- `journalctl -u mujina -n 100` for Mujina's own account.
- No boards: `lsusb | grep -E 'c0de|303a'` should list them. A board on
  stock firmware shows as `303a:1001`: flash it from the **Flash** tab.
- The page says a node lane has "no work": **Settings → Mining source →
  Test** on that node; the checklist names the problem and its fix.
- Forgot the password: `sudo mujinactl reset-password`.
- **Logs → Download debug bundle** collects everything needed to ask for
  help, with passwords hidden.

## Uninstall

```bash
sudo mujinactl uninstall          # keeps /etc/mujina and /var/lib/mujina
sudo mujinactl uninstall --purge  # removes those too, and the mujina user
```

Nodes installed by `mujinactl` are left running with their data; remove
them with `sudo systemctl disable --now bitcoind bchn` and their folders if
you want them gone.
