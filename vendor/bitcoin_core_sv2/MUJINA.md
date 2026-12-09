# bitcoin_core_sv2 0.6.0, vendored with Bitcoin Core v32 support

This is the published `bitcoin_core_sv2` 0.6.0 crate (MIT OR Apache-2.0, The
Stratum V2 Developers) with one addition, made for Mujina:

- `src/unix_capnp/v32x/`: a copy of the `v31x` module built against
  `bitcoin-capnp-types` 0.3.0, whose schema matches Bitcoin Core v32.0's
  `src/ipc/capnp` (same fields, methods and ordinals).
- Bitcoin Core v32 moved `BlockTemplate.submitSolution` to method `@10`, which
  also returns `reason` and `debug`. The v32x module reports a rejection with
  its reason and treats `duplicate` (Core already has the block) as success,
  the same as the upstream v32 work in stratum-mining/sv2-apps (PRs 881/911).
- `BitcoinCoreVersion::V32X` (`32`) selects it.

Nothing else differs from 0.6.0 except the change below. When a crates.io release supports Core v32,
point the workspace dependency back at it and delete this folder.

One more change, in all three versions (`v30x`, `v31x`, `v32x`): the backup
copy of a solved block under `<datadir>/solutions/` is best-effort. In 0.6.0 a
folder that couldn't be created stopped the block from being submitted, and a
file that couldn't be written panicked. Mujina runs as its own user, which
may not write in the node's data folder, so now both only log a warning and
the block always goes to Bitcoin Core.
`set_solutions_dir()` (on the runtime handle and each version) points that
backup somewhere else; Mujina uses `<state dir>/btc-solutions/`, next to the
BCH lane's `bch-solutions/`.
