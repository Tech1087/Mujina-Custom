# Changes in this fork

What Mujina-Custom adds to and changes from
[256foundation/mujina](https://github.com/256foundation/mujina). The code
split from upstream at `f7c45b4` (2026-10-27); later upstream fixes are
taken as listed in [docs/upstream.md](docs/upstream.md).

## Backup pool, fallback chain and clearer pool errors

- **Backup pool (pool 2)**: its own host, port, Stratum V1 or V2,
  authority key, user, password and coin (Settings → Mining source → Pool →
  Add a backup pool; `MUJINA_STRATUM2_*`). Each pool keeps its own record
  on the Pool page and in `GET /api/v0/pool` (`backup`).
- **Fallback chain.** A board whose lane has had no work for
  `MUJINA_CHAIN_FAILOVER_SECS` mines, in order: the backup pool (for pool
  boards), another lane in use, then the lanes set up but not in use (your
  nodes when mining to a pool, the node for the pool's coin first; the pool
  then the backup pool when mining to your nodes). Boards move back up the
  chain as soon as something higher has work. The backup pool and the
  unused lanes are started only when needed (halfway through the failover
  time of the step before) and stopped 5 minutes after. A V1↔V2 change of
  pool needs no restart. `MUJINA_FALLBACK=off` leaves out the unused
  lanes. Shown on the Fallback panel in Settings, on the dashboard and the
  Pool page while boards are on a fallback, in `mujinactl check`, and in the
  new `GET /api/v0/lanes`.
- **Time without work counts only while boards are present**, so startup
  (pools wait for the boards' hashrate before they connect) is never taken
  for an outage.
- **Turn off keeps a lane as a fallback**; **Mine to it now** puts it back
  in use. Setting up a pool while mining to your nodes asks whether to keep
  it as their fallback or to mine to it now.
- **A pool that refuses Mujina says why, and is tried again.** A Stratum V2
  refusal (`unsupported-protocol` on a job-declaration port,
  `unknown-user`, ...) or a refused V1 login used to stop that pool for
  good with a bare error code. Now the Pool page, the Settings card and
  `mujinactl check` show what the pool answered, what it means and what to
  do (e.g. which port), and the pool is tried again every 5 minutes while
  the fallback mines. A pool that can't be reached says why (the name
  doesn't resolve, nothing on the port, no answer, no V2 handshake).
- **Pool host check.** A host that is only a number (the port typed into
  the host box) or a malformed IP address is refused, on the form and when
  the settings are read. Host names and IPv4/IPv6 addresses, such as a
  pool on another machine of your network, are accepted.
- **node.sock carries only mining**: documented that every call Mujina-
  Custom makes to Core outside mining is RPC over HTTP; `bitcoin-cli` 31+
  defaults to the IPC socket, so `-noipcconnect` is recommended for your
  own scripts.
- Fixes for Rust 1.97's clippy (no change in behaviour).

## Standalone release

The fork was first built and run on one mining machine. This release makes
it installable on any Ubuntu 24.04 machine, with nothing left from that
machine:

- **No built-in payout address, worker, tag, address range, host name,
  user, folder or port.** A node lane does not start until you enter an
  address valid for its chain; the worker is the machine's name; the
  coinbase tag is empty; ports are detected or chosen. Tests use published
  vectors (BIP-173/BIP-350, the CashAddr spec) and documentation address
  ranges.
- **Installer** (`deploy/install.sh`) and **`mujinactl`** (check, update
  with rollback, verified node installs and updates, setup code, password
  reset, HTTPS, peer-guard, uninstall). Builds from source with a private
  Rust toolchain; runs Mujina as its own `mujina` user. See
  [docs/install.md](docs/install.md).
- **No system tuning.** The old machine's tuning script and services are
  gone (no CPU, power, network, swap or kernel settings). What is kept is
  what the boards need: their serial ports in `dialout`, and a udev rule
  that turns USB autosuspend off for the boards alone and keeps
  ModemManager off them.
- **Lanes.** Pool, Bitcoin Core and Bitcoin Cash Node can all run at once,
  each board on one of them (Pool / BTC / BCH per board), instead of one
  "mining mode" for every board. See
  [docs/mining-sources.md](docs/mining-sources.md).
- **Live source swapping.** Changing a pool, node, link or address applies
  at once, without a restart; boards keep the old source until the new one
  has work, and never move onto a source with no work.
- **Bitcoin Core over IPC, RPC or both.** New RPC path
  (`getblocktemplate` with segwit, `submitblock`). With both: IPC first,
  failover to RPC at once when IPC has no work or RPC sees a newer tip for
  10 s, fail-back after 60 s healthy on the same tip, and every block found
  over IPC also submitted over RPC.
- **Node finder** (processes, systemd units, usual folders; reads
  `bitcoin.conf` as the node does; tells Core and BCHN apart by their
  version string) with **Mine to it?**; manual entry, including a remote
  Bitcoin Cash Node.
- **Test checklist** for a node, every failing line with its fix, and
  **fixes** made only after you see the exact change (diff) and confirm it
  with your password: backup first, check after, automatic rollback, and
  **Undo** later. They run through a narrow root helper with one sudoers
  rule.
- **First run** opens Settings → Mining source with the finder already run.
- **Login for changes**: setup code, Argon2id password, sessions with CSRF
  tokens, the password again for node changes, API tokens, LAN-only by
  default, HTTPS on by default from the installer, security headers. See
  [docs/security.md](docs/security.md).
- **peer-guard** is optional (off by default), finds this machine's own
  networks from its interfaces instead of a written-in range, and reads the
  linked nodes from Mujina's settings. See
  [docs/peer-guard.md](docs/peer-guard.md).
- Upstream's fixes since the split: serial ports ordered by interface
  number; boards stopped only on shutdown; routing kept past an error;
  `url` 2.5.9.
- Upstream's project files back in place (CI, audit, dependency cooldown,
  containers with `capnproto`, contributing and style guides, justfile).

## Boards

- One driver for the **NerdQX** and the **NerdQAxe++ Rev 6.1** over USB
  (raw bridge firmware: `c0de:caf2`, `c0de:caf1`), each with a profile from
  the NerdQAxePlus firmware: voltage and clock envelope, regulator trip,
  input cap, fan PID, overheat latch, version rolling, presets.
- Per-chip clocks, per-chip temperature (NerdQX diodes), per-chip hashrate
  from each chip's own counter, hardware-error share from register 0x4C.
- Core voltage shown as set, measured (smoothed as the firmware shows it)
  and raw.
- **Firmware-default settings** for each board model on a board Mujina has
  not seen.
- **Regulator fan**: Linked (follows the ASIC fan, the default), PID (its
  own target on the regulator's temperature) or Manual, per board.
- **Fans to 100% when Mujina stops** (restart, shutdown, reboot): chips
  parked with the rails off, fans at full until Mujina takes the board
  again.
- **No false overheat at boot**: chip diodes are read, and the chip limit
  applies, only while the core rail is up; the latch needs two readings in
  a row over a limit.
- **A board that fails to start is tried again** (5 s, 10 s, 20 s, then
  every 30 s) while it stays plugged in.
- **Flash** tab: put the raw bridge on a board, or stock ESP-Miner back,
  with image checks and BOOT-button guidance; Mujina lets go of the board
  while it is flashed.

## Tuners

Each board model runs its own:

- **NerdQX**: runs on the host: a shared base clock plus a trim per chip, judged on each chip's valid and
  error counters; hashrate and efficiency modes; chip temperature, fan,
  power and current limits; a proven point restored on start.
- **NerdQAxe++**: the thermal tuner: chip health from the chips' own
  counters, a point table of what each clock and voltage measured on the
  board, heat per watt learned per board, weak-chip clock trims kept only
  when they pay, regulator current treated as a limit.

See [docs/boards.md](docs/boards.md) and
[docs/nerdqaxe-tuner.md](docs/nerdqaxe-tuner.md).

## Jobs and version rolling

- Jobs every 500 ms, as the firmware does (ntime once a second, the next
  extranonce in between).
- Version rolling follows each chip's clock by default, or a fixed rate.
- Share-path timing (new work to the chips, a nonce to its source) in
  `GET /api/v0/miner`.

## Mining sources

- **Bitcoin Core over IPC** with the SRI template-provider and channel
  libraries (no pool process): templates pushed on new blocks, fee-driven
  refreshes, coinbase checked against your address before any board
  hashes it, a backup copy of each found block (which never holds up the
  submission).
- **Bitcoin Cash Node** over RPC long-poll, refusing any node that isn't
  Bitcoin Cash Node.
- **Pools**: Stratum V1 and V2 with payout checks for SV2 solo pools.
- A board whose lane has no work is lent to another lane until its own has
  work again.

## Web page

Served by `mujina-minerd` itself on port 8088: dashboard (ring gauges,
hashrate history, a card per chain), boards (every chip, tuner state and
decisions, settings), Bitcoin and Bitcoin Cash (node, work, shares, odds,
found blocks, peers), pool, system (read only), logs and a debug bundle,
Flash, peer-guard, and Settings (mining source cards, security, controls,
`mujina.env`). Works on a phone: the tabs scroll as one strip, tables
become one block per row, nothing scrolls sideways. See
[docs/web-ui.md](docs/web-ui.md).

## Removed from upstream's feature set

- Bitaxe Gamma and EmberOne00 board support, and the CPU miner as a board
  (its hasher drives the simulated boards of a `--features sim` build).
