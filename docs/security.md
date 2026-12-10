# Security

The web page can change what Mujina mines, edit node configs, restart nodes
and flash boards, so changes are behind a password. This page lists what
protects what.

## The web page

**First run.** Until an admin password is set, nothing can be changed. The
installer prints a one-time **setup code** (also in
`/var/lib/mujina/setup-code`, readable by root and Mujina's user only; `sudo
mujinactl setup-code` shows it). The page asks for it and a new password
(10 characters or more). The code is used up then. `sudo mujinactl
reset-password` forgets the password and makes a new code.

**Viewing** is open on your LAN by default, so a phone on the same Wi-Fi
can watch the miner. `MUJINA_UI_VIEW_NEEDS_LOGIN=1` closes it too.

**Every change** needs a login session:

- the session is an HttpOnly, `SameSite=Strict` cookie that ends after 12
  hours without use (`Secure` over HTTPS);
- every change also carries a per-session token in the `X-Mujina-CSRF`
  header, and a request from another site's page (a cross-site `Origin`) is
  refused, so another web page you visit can't act through your browser;
- sessions live in memory: restarting Mujina logs everyone out.

**Node changes** (bitcoin.conf edits, node restarts, undoing a node change)
and changing the password ask for the password again if it was last
entered more than 5 minutes ago.

**Wrong passwords**: 5 tries per client address, then a pause that doubles
each time up to 15 minutes.

**LAN only.** Requests from outside private address ranges (loopback,
10/8, 172.16/12, 192.168/16, link-local, 100.64/10 and the IPv6
equivalents) are refused. `MUJINA_UI_ALLOW_PUBLIC=1` lifts that, for a page
behind your own reverse proxy. Don't forward the port on your router.

**HTTPS** is on by default from the installer: a self-signed certificate
for the machine's name and LAN address (`/etc/mujina/tls`, key readable by
root and Mujina only). The installer prints its SHA-256 fingerprint; check
it against the browser's warning the first time. `sudo mujinactl https
off` goes back to plain HTTP, where the password crosses your LAN
unencrypted. To use your own certificate, set `MUJINA_UI_TLS_CERT` and
`MUJINA_UI_TLS_KEY` in `/etc/mujina/mujina.env`.

**Headers.** The page is sent with a Content-Security-Policy that allows
only its own scripts and connections (no inline scripts, no framing), and
every answer with `X-Frame-Options: DENY`, `X-Content-Type-Options:
nosniff` and `Referrer-Policy: no-referrer`.

**Storage.** The password is kept as an Argon2id hash in
`/var/lib/mujina/console-auth.json` (mode 0600). Pool and RPC passwords are
in `/etc/mujina/mujina.env` (mode 0600) and are never sent to the page: it
shows only whether one is set.

## API tokens

For scripts, **Settings → Security → API tokens** makes a token, shown once:

- **read-only**: everything the page can see;
- **admin**: changes too, except node changes, which always need a person
  with the password.

Send it as `Authorization: Bearer <token>`. Tokens are stored as SHA-256
hashes and can be deleted on the same page. The local API on
`127.0.0.1:7785` (`MUJINA_API_LISTEN`) answers this machine only and needs
no token, for `mujina-cli`, the TUI and the watchdog.

## What runs as root

Mujina runs as its own system user `mujina` (groups `dialout` for the
boards' serial ports and `systemd-journal` for the Logs page), never as
root. Two things run as root:

- **The node helper** (`/usr/local/libexec/mujina/mujina-node-helper`),
  through one sudoers rule for that file and its six verbs. It reads nodes,
  and changes only what [mining-sources.md](mining-sources.md#the-node-helper)
  lists, after a plan you saw and confirmed with your password, with a
  backup and automatic rollback. It never writes `*notify` keys or
  `includeconf`, which could run commands.
- **peer-guard**, when you turn it on (off by default): see
  [peer-guard.md](peer-guard.md).

## Downloads

- Rust's installer is checked against its published SHA-256.
- Bitcoin Core: `SHA256SUMS` must be signed by at least 2 Guix builders,
  and the tarball must match it.
- Bitcoin Cash Node: the tarball's hash must be in the signed checksum
  lists of at least 2 release signers from the project's key list.
- Mujina itself is built from the source you cloned (`--locked`, so the
  dependency versions are exactly those in `Cargo.lock`).

## Reporting a problem

Open an issue on [Tech1087/Mujina-Custom](https://github.com/Tech1087/Mujina-Custom/issues).
For something that should not be public, say so in the issue without the
details and ask for a private channel.
