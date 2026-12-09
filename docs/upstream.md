# Upstream: what this fork takes from 256foundation/mujina

This fork's code split from upstream at `f7c45b4` (2026-10-27). Upstream's
`main` was reviewed again up to `4444484` (the newest commit when this
branch was made). Each commit since the split, and what happened to it:

| Upstream commit | What it does | Here |
|---|---|---|
| `3b51b8b` fix(usb): order serial ports by interface number | a board's control and data serial ports were matched in enumeration order, which is not stable | **Taken** as is (`transport/usb/linux.rs`) |
| `a6eb6d8` refactor(backplane): move the shutdown wait into the backplane | `Backplane::run(shutdown)` owns the wait for shutdown | **Taken** (adapted to this fork's backplane) |
| `08462cf` test(backplane): failing test for boards stopping at startup | test | **Taken** (adapted): boards keep running after the transports finish enumerating |
| `5f63853` fix(backplane): stop boards only on shutdown | boards were stopped when the transports' event channels closed | **Taken** |
| `e248a02` refactor(backplane): keep routing past an error | one failing board no longer stops routing for the others | **Taken** |
| `5443a62` test(backplane): failing USB removal test | test for the next commit | Not taken: written against upstream's typed device keys (below) |
| `e960d20` fix(backplane): ignore removal of other devices | unplugging any USB device stopped a board | **Already fixed here**: this fork matches a removal to a board by the board's own device path, and names a board without a serial number after its device path, so two such boards never share an entry |
| `2676cf0` refactor(transport): type the device identifiers | typed device IDs across transports | **Skipped**: a refactor with no behaviour change, across code this fork has changed heavily (simulated boards, the NerdQX/NerdQAxe++ driver, flashing); the fixes above don't depend on it |
| `2686be6` refactor(transport): unify the device events | one event type for all transports | **Skipped**, same reason |
| `4444484` chore(deps): update url to 2.5.9 | dependency update | **Taken** (`Cargo.lock`) |

Upstream's project files are kept as upstream has them: `LICENSE`,
`CONTRIBUTING.md`, `CODE_STYLE.md`, `.editorconfig`, `.cargo/config.toml`,
the `justfile` and `tools.just`, `scripts/`, the CI, audit and
dependency-cooldown workflows, and the containers (`Containerfile` and
`build.Containerfile`, which here also install `capnproto` for the Bitcoin
Core IPC interface). Upstream's docs that still apply are kept (`api.md`, `architecture.md`);
`container.md` and `cpu-mining.md` are not, since they describe the CPU
miner.

## What upstream has that this fork does not

- **Bitaxe Gamma** and **EmberOne00** board support: this fork's board code
  is the NerdQX / NerdQAxe++ driver. The justfile's Bitaxe hardware-test
  recipe is removed for that reason.
- **The CPU mining backend** (`MUJINA_CPUMINER_THREADS`): here the CPU
  hasher drives the simulated boards of a `--features sim` build instead
  (see [building.md](building.md#run-without-hardware)).

## Reviewing again later

```bash
git remote add upstream https://github.com/256foundation/mujina.git   # once
git fetch upstream
git log --oneline 4444484..upstream/main
```
