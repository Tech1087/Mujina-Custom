# Stratum V2

Mujina can mine directly against a Stratum V2 pool such as SRI's `pool_sv2`,
with no translator proxy. It opens one **extended channel** over a
Noise-encrypted connection and authenticates the pool with its authority key.

SV2 support is built on SRI's `stratum-core` 0.6.0, the exact crate set
`pool_sv2` from sv2-apps v0.8.0 is built against.

## Configuration

Point the pool URL at the SV2 endpoint, with the pool's
`authority_public_key` as the path:

```
stratum2+tcp://<host>:<port>/<authority_public_key>
```

The pool user becomes the channel's `user_identity`. `pool_sv2` decides the
payout from it:

| user                                   | payout                                   |
|----------------------------------------|------------------------------------------|
| `sri/solo/<address>/<worker>`          | 100% to `<address>` (recommended)        |
| `sri/donate/<pct>/<address>/<worker>`  | `(100 - pct)%` to `<address>`            |
| `<address>.<worker>`                   | at least 90% to `<address>` (legacy)     |
| anything else                          | pool's own `coinbase_reward_script`      |

If the miner has a name set, it is appended as `.<name>`, which `pool_sv2`
treats as part of the worker label.

The password is not used.

## Payout guard

When the identity names an address, Mujina checks the coinbase of **every job
before hashing it** and refuses work that doesn't pay that address the share
the identity calls for. You'll see this at startup:

```
SV2 payout guard active  address=bc1q...  min_percent=100
```

and this if a job ever fails the check (no hashing happens on it):

```
Job does not pay the configured address; refusing it
```

## Test against a local pool_sv2 without boards

With a `cargo build --release --features sim` binary (one CPU thread hashing
behind a simulated NerdQX):

```bash
MUJINA_USB_DISABLE=1 MUJINA_SIM=1 MUJINA_SIM_DUTY=50 MUJINA_UI_LISTEN=off \
MUJINA_POOL_URL="stratum2+tcp://127.0.0.1:43333/<authority_public_key>" \
MUJINA_POOL_USER="sri/solo/<address>/rig1" \
MUJINA_STATE_DIR="$(mktemp -d)" \
MUJINA_API_LISTEN=127.0.0.1:7785 \
./target/release/mujina-minerd
```

The `MUJINA_POOL_*` variables are only read when the state directory has no
saved settings, so use a fresh `MUJINA_STATE_DIR` for the test.

Healthy output, in order:

```
SV2 payout guard active
Connecting to SV2 pool
SV2 extended channel open   channel_id=…  extranonce_size=…  difficulty=…
New block template          job_id=…  prev_hash=…
First share accepted by pool
```

## Failure messages

| Message                                                   | Meaning                                                        |
|-----------------------------------------------------------|----------------------------------------------------------------|
| `Noise handshake failed … wrong authority key?`           | URL key doesn't match the pool's `authority_public_key`        |
| `pool rejected SetupConnection: …`                        | Protocol/flags refused (fatal, no reconnect)                   |
| `pool refused the channel: … (check the user identity)`   | `user_identity` rejected, e.g. invalid address (fatal)         |
| `Job does not pay the configured address; refusing it`    | Payout guard tripped; nothing is mined on that job             |
| `Malformed job from pool; not mining it`                  | Coinbase parts didn't assemble into a transaction              |
| `No work from pool; recycling connection`                 | 10 minutes without a job; reconnects                           |

## Implementation notes

- `src/stratum_v2/` — Noise transport (`noise.rs`), URL parsing (`url.rs`),
  payout guard (`payout.rs`).
- `src/job_source/stratum_v2.rs` — the job source. Extended-channel jobs map
  onto `MerkleRootKind::Computed`, the same path Stratum v1 uses, so the
  scheduler is unchanged.
- Mujina rolls at most 8 extranonce bytes. If a pool grants more, the extra
  leading bytes are pinned to zero in both the coinbase and the submitted
  share.
- Tests in `src/job_source/stratum_v2.rs` run a mock pool with a real Noise
  responder and SRI's own merkle code. Mainnet block 881,423, split as an SV2
  pool would send it, must round-trip to that block's real header hash.
  `cargo test --lib manual_mock_pool_for_daemon -- --ignored --nocapture`
  starts the same mock on 127.0.0.1:43399 for exercising the real daemon.
