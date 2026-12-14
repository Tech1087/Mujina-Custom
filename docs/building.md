# Building and developing

For installing on a mining machine, use [install.md](install.md): the
installer builds from source for you. This page is for working on the code.

## Requirements

- Rust, current stable ([rustup.rs](https://rustup.rs)).
- On Debian or Ubuntu:

  ```bash
  sudo apt-get install build-essential pkg-config libudev-dev libssl-dev capnproto libcapnp-dev
  ```

  `capnproto` / `libcapnp-dev` are for the Bitcoin Core IPC interface
  (`vendor/bitcoin_core_sv2`), `libudev-dev` for USB discovery, `libssl-dev`
  for HTTPS.

The build downloads Swagger UI once (for `/swagger-ui`). Offline, point
`SWAGGER_UI_DOWNLOAD_URL` at a local copy:
`SWAGGER_UI_DOWNLOAD_URL=file:///path/to/swagger-ui-<version>.zip`.

## Build

```bash
cargo build --release
```

Binaries in `target/release/`:

- `mujina-minerd`: the daemon (boards, tuners, job sources, web page, API);
- `mujina-cli`: command-line client for the API;
- `mujina-tui`: terminal dashboard.

## Run without hardware

The `sim` feature adds simulated boards that hash on one CPU thread, so the
whole thing runs, web page and tuners included:

```bash
cargo build --release --features sim
MUJINA_SIM=both MUJINA_USB_DISABLE=1 MUJINA_STATE_DIR=$(mktemp -d) \
MUJINA_STRATUM_URL=stratum+tcp://pool.example:3333 MUJINA_STRATUM_USER=bc1q...rig \
  ./target/release/mujina-minerd
```

`MUJINA_SIM=1` is a NerdQX, `pp` a NerdQAxe++, `both` one of each. Then open
`http://127.0.0.1:8088`; the setup code is in the state folder's
`setup-code`. Without any source set up, `MUJINA_DUMMY_SOURCE=1` gives the
boards a dummy job to hash.

The CPU hashes at kilohashes, so the page reads a tiny hashrate against the
model's terahashes. `MUJINA_SIM_SHOW=model` (for demos and screenshots)
gives the CPU an easy share target and credits each share with the
modelled hashrate for the time since the board's last one, so hashrate,
efficiency and odds read as a real board's would. The shares stay real:
those that meet the pool's or node's target are sent as usual.
`MUJINA_SIM_DUTY` sets the CPU's share (default 10%).

To mine against your own node in development, use regtest:

```bash
bitcoin-node -regtest -ipcbind=unix -server=1 -daemon
```

and link it in the page with **Test network** ticked (a regtest address,
`bcrt1…`). Generate a block now and then (`bitcoin-cli -regtest
generatetoaddress 1 <address>`) to leave initial block download.

## Tests

```bash
cargo test -p mujina-miner --features sim --lib          # the daemon (about 750 tests)
python3 -B -m unittest discover -s deploy/helper -p '*_test.py'   # the node helper
shellcheck -S warning deploy/mujinactl deploy/install.sh
```

The repository's CI (`.github/workflows/ci.yml`) runs formatting, clippy and
the tests.

## Where things are

| Path | What |
|---|---|
| `mujina-miner/src/board/` | NerdQX / NerdQAxe++ driver (`nerd.rs`), profiles, fan control, simulator |
| `mujina-miner/src/tuner/` | NerdQX tuner (`core.rs`, `driver.rs`), NerdQAxe++ thermal tuner (`thermal.rs`) |
| `mujina-miner/src/job_source/` | pool (Stratum V1/V2), Bitcoin Core IPC (`bitcoin_ipc.rs`), getblocktemplate for BTC and BCH (`gbt.rs`), IPC+RPC failover (`core_link.rs`) |
| `mujina-miner/src/sources.rs` | which lanes run, reading the settings file, live swapping |
| `mujina-miner/src/scheduler.rs` | lanes, board routing, pending replacements, failover |
| `mujina-miner/src/console/` | the web page: data, node finder and checklist (`link.rs`), login (`auth.rs`), HTTPS (`tls.rs`), settings file (`envfile.rs`), flashing |
| `deploy/` | installer, `mujinactl`, node helper, units, udev rule, sudoers rule, peer-guard |
| `firmware/` | the raw bridge firmware images the Flash tab offers |

See [architecture.md](architecture.md) for how the daemon fits together.
