# Bundled board firmware

The web UI's Flash page offers every merged ESP32-S3 image (`*.bin`, written
at 0x0) under this folder, with the label, kind and board from the `.json`
next to it, and checks it against `SHA256SUMS` when there is one.

- `nerdqx-raw/`: the NerdQX USB bridge (c0de:caf2) that Mujina drives.
- `nerdqaxe-raw/`: the NerdQAxe++ Rev 6.1 USB bridge (c0de:caf1), 0.1.1,
  rebuilt from the nerdqx-raw tree (see its source zip's README).

Stock ESP-Miner images come from GitHub on the Flash page (or are uploaded);
they are kept in `$MUJINA_STATE_DIR/firmware/`.
