# Mining sources: pool, Bitcoin Core, Bitcoin Cash Node

Mujina gets work from up to three **lanes** at once, and each board mines
one of them:

| Lane | Source | Pays |
|---|---|---|
| `pool` | a Stratum V1 or V2 pool | as the pool pays |
| `btc` | your own Bitcoin Core, over IPC, RPC or both | 100% of each block you find, to your address |
| `bch` | your own Bitcoin Cash Node (this machine or another), over RPC | 100% of each block you find, to your address |

```
Pool (Stratum V1/V2) ─────────┐                       ┌── board 1  (pool)
Bitcoin Core ──IPC / RPC──────┼── Mujina scheduler ───┼── board 2  (BTC)
Bitcoin Cash Node ──RPC───────┘                       └── board 3  (BCH)
```

Everything here is set in the web page under **Settings → Mining source**,
and applied at once: no restart, and boards never stop hashing while a
source is swapped (see [Live swapping](#live-swapping)). The settings end up
in `/etc/mujina/mujina.env` (listed at the end), so they can also be edited
by hand.

There is **no default payout address**. A node lane does not start until
it has an address that is valid for its chain (a mainnet `bc1…`/`1…`/`3…`
address for BTC; a CashAddr or legacy address for BCH, checked against the
node's chain). The pool lane needs a pool user.

## First run

When nothing is set up, the page opens **Settings → Mining source** with the
node finder already run. A fresh install with no node starts with the pool
form.

## The node finder

**Nodes on this machine** (with **Look again**) asks the node helper (below) to look for Bitcoin nodes on
this machine:

- running `bitcoind` / `bitcoin-node` processes and their command lines;
- systemd units that start one (`bitcoind.service`, `bchn.service`, or any
  unit whose `ExecStart` runs a node);
- the usual data folders (`~/.bitcoin`, `/var/lib/bitcoind`,
  `/var/lib/bchn`, `~/.bitcoin-cash`, …).

For each one it reads `bitcoin.conf` (with `-conf=`, `-datadir=`,
`includeconf=` and per-chain sections as the node itself would), and reports
the chain, RPC port, cookie, IPC socket, and whether Mujina's user can read
the cookie and use the socket. Bitcoin Core and Bitcoin Cash Node are told
apart by the version they report (`/Satoshi:…/` vs `/Bitcoin Cash
Node:…/`), never by folder names.

Each found node has **Mine to it?**: it opens the node form filled in, runs
the test checklist, and asks before saving anything.

**Enter one by hand** takes a data folder or `bitcoin.conf` path (**Read
it** fills in the rest), or a URL and login for a node on another machine.
Bitcoin Cash Node may be remote; Bitcoin Core over IPC must be on this
machine (the socket is a local file).

## The test checklist

**Test** checks the node before it is saved, and every line that fails says
how to fix it:

| Check | Passes when |
|---|---|
| reachable | the RPC answers (cookie or user/password accepted) |
| software | it is the node the lane needs (Bitcoin Core for BTC, Bitcoin Cash Node for BCH) |
| mainnet | the chain is `main` (regtest, testnet or signet only with **Test network** ticked, for testing Mujina itself) |
| synced | not in initial block download |
| version | Core 30 or newer for IPC (Mujina asks the node which IPC schema it speaks) |
| ipc | the socket exists and Mujina's user can connect to it |
| template | the node hands out a block template (`getblocktemplate`, or IPC `createNewBlock`) |
| address | valid for this chain |
| cookie | Mujina's user can read it (when a cookie is used) |

### Fixes

Some failures have a **Fix** button. Nothing is changed until you have seen
the exact change and confirmed it with your password:

| Fix | What it changes |
|---|---|
| `ipcbind` | adds `ipcbind=unix` to `bitcoin.conf`; restarts the node |
| `server` | adds `server=1` (RPC on); restarts the node |
| `cookie_group` | adds `rpccookieperms=group` (Core 28+), adds Mujina's user to the node's group, gives the group traverse on the data folder; restarts the node |
| `socket_group` | makes the IPC socket group-usable now, and after each node start through a drop-in on the node's own unit (Bitcoin Core makes the socket owner-only and has no option for it); adds Mujina's user to the node's group; no restart |
| `rpcauth` | adds an `rpcauth=mujina:…` line with a new random password, and saves that login in Mujina's settings; restarts the node. Works with any node version |

How a fix runs:

1. **Plan**: the helper works out the change and shows it as a diff
   (`bitcoin.conf`, drop-in file, group membership, folder modes).
2. **Confirm**: you enter your password (node changes always ask again).
3. **Apply**: the helper backs up every file it will touch to
   `/var/lib/mujina/helper-backups/<time>/`, makes the change, restarts what
   the plan said, and checks the result. If the node does not come back, or
   the check fails, everything is put back from the backup.
4. Mujina restarts itself when a fix added it to a group (new groups apply
   to new processes only); the page waits for it.

**Settings → Security → Node changes** lists every applied fix with
**Undo**, which restores that backup.

### The node helper

`/usr/local/libexec/mujina/mujina-node-helper` is the only thing Mujina runs
as root, through one sudoers rule (`/etc/sudoers.d/mujina`) that allows that
file with one of its verbs (`scan`, `describe`, `plan`, `apply`, `rollback`,
`backups`) and nothing else. It reads a JSON request on stdin. It can write
only:

- `ipcbind`, `rpccookieperms`, `server` and `rpcauth=mujina:` lines in a
  `bitcoin.conf` the scan found (never `*notify` keys or `includeconf`);
- Mujina's user's membership of a node's group, and group traverse on that
  node's data folder;
- the IPC socket's group and mode, and a `50-mujina-ipc.conf` drop-in on
  the node's own systemd unit;
- a restart of that node's unit, or of Mujina.

`apply` needs a plan token from a `plan` made in the last few minutes, so a
change can't be applied that wasn't shown first.

## Bitcoin Core: IPC, RPC or both

Pick the link when linking Core:

**IPC** (Core 30 or newer, `ipcbind=unix`). Mujina talks to Core's
multiprocess IPC interface, the same one Stratum V2's template provider
uses: templates are pushed the moment a new block arrives, and a found
block goes straight back over the socket. This is the fastest way to new
work. Mujina links the same SRI libraries as `pool_sv2`
(`bitcoin_core_sv2` for the template loop and `channels_sv2` for the
coinbase, share checks and block detection), so there is no pool process,
no Noise keys and no extra port.

**RPC** (any recent Core). Mujina long-polls `getblocktemplate` with the
segwit rule, builds the coinbase (BIP34 height, `Sv2/<tag>//`, your payout,
the witness commitment from `default_witness_commitment`), and submits
found blocks with `submitblock`. New blocks arrive with the long-poll.

**Both** (recommended when IPC works). IPC is used, with RPC standing by:

- **Fail over to RPC at once** when IPC has no work (socket gone, Core
  restarting, a template that can't be used), or when RPC shows a newer
  chain tip than IPC for 10 seconds.
- **Fail back to IPC** after it has been healthy for 60 seconds on the same
  tip as RPC.
- **Every block found over IPC is also submitted over RPC.** Mujina asks
  Core for the block's transactions after submitting it, assembles the full
  block, and sends it with `submitblock`; Core answers `duplicate` when IPC
  already got it there, which is the expected answer.

Only the active path gets hashrate; the standby path keeps its template
fresh. The Bitcoin page shows the link, the active path, both paths' state
and how many times it has switched.

**node.sock carries only mining.** Everything else Mujina-Custom runs
against Core (peer-guard, `mujinactl`, the node helper, the node pages)
uses RPC over HTTP, never `bitcoin-cli`. Since Core 31, `bitcoin-cli` uses
the node's IPC socket by default when it can reach it
(`-ipcconnect=auto`); if you run `bitcoin-cli` yourself, or from your own
scripts, add `-noipcconnect` to keep it on RPC. (Bitcoin Cash Node's
`bitcoin-cli` has no such option and needs none.)

## Bitcoin Cash Node

Bitcoin Cash has no IPC; Mujina uses RPC `getblocktemplate` long-poll and
`submitblock`, with a fresh template for fees every
`MUJINA_BCH_TEMPLATE_REFRESH` seconds (default 30). The coinbase has the
BIP34 height, the tag and a 100% payout. BCH needs a coinbase of at least
65 bytes; a payout and a tag always make it longer, so a shorter one means
something is wrong and that job is refused. Mujina refuses to mine BCH to a
node that is not Bitcoin Cash Node, so it can never send BCH-style blocks to
Bitcoin Core.

Bitcoin Cash upgrades its network every year (usually May 15), and each
Bitcoin Cash Node release stops working at a set date after that. Keep the
node current (`sudo mujinactl update-nodes` for one it installed). The
Bitcoin Cash page shows the node's own warning when it knows it is out of
date.

## Pool

**Settings → Mining source → Pool**: Stratum V1 (`stratum+tcp://host:port`)
or V2 (`stratum2+tcp://host:port/<authority public key>`), user (an address
for solo pools, optionally `.worker`), password, and which coin it mines
(for the dashboard). **Test** connects and, for V1, sends
`mining.subscribe`. See [stratum-v2.md](stratum-v2.md) for V2 payout
modes.

The host is a host name (`solo.ckpool.org`) or an IP address
(`192.0.2.10`, e.g. a pool on another machine of your network); the port
goes in its own box. A host that is only a number (`3336`, the port in the
wrong box) or an address with the wrong number of parts (`192.0.2.10.8`) is
refused, on the form and when Mujina reads its settings.

**Backup pool**: under the Pool card, **Add a backup pool** sets pool 2:
its own protocol (it may be V1 when the pool is V2, or the other way
round), host, port, authority key, user, password and coin. It is mined
only while the pool has no work ([Fallback](#fallback)). **Remove backup**
deletes its settings.

While you mine to your nodes, the pool form asks whether to **Keep as a
fallback** (mined only when every node has no work) or **Mine to it now**.

### When a pool refuses Mujina

A pool can answer, and still turn Mujina away: a Stratum V1 pool refuses
the user and password, a Stratum V2 pool answers `SetupConnection` or the
channel with an error code. The Pool page, the Pool card in Settings and
`mujinactl check` then say what the pool answered, what it means and what
to do:

| The pool answered | Meaning | What to do |
|---|---|---|
| `unsupported-protocol` (V2) | this port speaks another part of Stratum V2 (job declaration or template distribution), not mining | use the pool's Stratum V2 mining port (on ckpool, 3336) |
| `protocol-version-mismatch` (V2) | another Stratum V2 version | check the pool's V2 address, or use its V1 port |
| `unsupported-feature-flags` (V2) | the pool wants something Mujina doesn't do (job declaration, a header-only channel) | use the pool's standard mining port |
| `unknown-user` (V2) | the pool doesn't accept this user | check the user (your account, or your address for solo pools) |
| V1 `mining.authorize` refused | wrong user or password | check them (most pools take `x` as the password) |

Mujina tries a refusing pool again every 5 minutes (it used to stop for
good), and its boards mine the fallback meanwhile, so the pool is used
again as soon as it is fixed. A pool that can't be reached says why too:
the host name doesn't resolve, nothing answers on the port, no answer at
all, or (V2) no Stratum V2 handshake on that port.

## Which board mines which lane

**Settings → Mining source → Which board mines what** (and each board's panel on the Boards
page) has Pool / BTC / BCH buttons per board, for the lanes that are on. A
board with no choice goes to the default lane, or, without one, the boards
are spread over the running lanes. It is saved as `MUJINA_BOARD_CHAINS`
(`<part of the board's name>=<lane>`, comma separated) and applied live.

## Fallback

A board never sits idle while something set up has work. When its lane
has had no work for `MUJINA_CHAIN_FAILOVER_SECS` (default 120 s; 0 =
never), it mines the first of these that has work:

1. **the backup pool**, for boards on the pool;
2. **another lane in use** (e.g. Bitcoin Cash Node for a Bitcoin board);
3. **the lanes set up but not in use**: your nodes when you mine to a pool
   (the node for the pool's coin first), the pool and then the backup pool
   when you mine to your nodes.

So, mining to a pool: pool 1 → pool 2 → your nodes. Mining to your nodes:
the other node → pool 1 → pool 2.

Every 5 seconds each board moves **back up the chain** as soon as something
higher has work: home to its own lane first, otherwise to the best step
that has work (a board on your node moves to pool 2 when pool 2 answers,
and to pool 1 when pool 1 does).

- The backup pool and the lanes not in use run only when they are needed.
  Each is started halfway through the failover time of the step before it
  (60 s by default), so it has connected by the time boards may move, and
  stopped 5 minutes after it was last needed. A pool you don't use sees no
  connection from Mujina otherwise.
- Changing between Stratum V1 and V2 needs no restart: each pool is its own
  source, and a board just changes source.
- Time without work counts only while boards are present: starting up
  (boards not reported yet, pools waiting for their hashrate) is no outage.
- A lane kept as a fallback is a lane that is set up but turned off: **Turn
  off** keeps the settings, so the lane stays in the chain.
- `MUJINA_FALLBACK=off` (the **Fall back to what is set up but not in use**
  box on the Fallback panel) leaves out step 3. The backup pool and the
  other lanes in use are still used.

**Where a block pays**: on a pool, the pool pays its user (your pool
account, or for solo pools the address in the user); on your node, the
node's payout address. All of them are yours; it only matters for where to
look.

**Where it shows**: Settings → Mining source → **Fallback** lists the chain
and what each step is doing (`ready`, `connecting`, `standing by`, `in use`,
or why it could not start). While boards are on a fallback, the dashboard,
the Pool page and `mujinactl check` say so in one line, e.g. "The pool has
had no work for 4 min: 2 boards mine the backup pool until it has work
again." `GET /api/v0/lanes` has the same, and the Pool page shows pool 1 and
pool 2 side by side while both run.

## Live swapping

Changing a lane's source (a new pool, Core relinked from RPC to IPC, a new
address) starts the new source next to the old one. Boards keep mining the
old one until the new one has sent its first job; then they move over and
the old one is stopped. If the new one never gets work, nothing moves and
the page says why. A board is never moved onto a source with no work.

Turning a lane off moves its boards to another running lane first.

## Payout, tag and worker

- **Address**: per node lane, required, checked for its chain. Every job's
  coinbase is checked against it before any board hashes it.
- **Coinbase tag** (`MUJINA_COINBASE_TAG`, empty by default): text in the
  blocks your boards find on your own nodes, as `Sv2/<tag>//`.
  `MUJINA_BTC_COINBASE_TAG` / `MUJINA_BCH_COINBASE_TAG` override it per chain.
- **Worker** (`MUJINA_WORKER_NAME`): the machine's name unless set.

A backup copy of every block found on your own node is saved in
`/var/lib/mujina/btc-solutions/` or `/var/lib/mujina/bch-solutions/`. The
backup never holds up the block itself.

## Status and logs

- The Bitcoin and Bitcoin Cash pages: the node, the work Mujina is on
  (height, template age, reward), shares, best share, odds, found blocks.
- API: `GET /api/v0/node` (BTC), `/api/v0/bch`, `/api/v0/pool` (with the
  backup pool in `backup`), `/api/v0/nodes` (all three), `/api/v0/sources`,
  `/api/v0/lanes` (lanes in use, the fallback chain, and where the boards
  are while on a fallback).
- Log lines to look for (`journalctl -u mujina -f`): `Bitcoin Core is
  supplying work`, `New block template`, `First share checked and
  accepted`, `Switched source`, and on a block `BLOCK FOUND`.

## Failure behaviour

- A node stops or restarts: that lane's work is cleared and Mujina
  reconnects with backoff (1 s to 60 s). Its boards follow the
  [fallback](#fallback) after the failover time, or idle if there is none.
- A pool can't be reached: the same, with backoff up to 60 s. A pool that
  refuses Mujina is tried again every 5 minutes
  ([When a pool refuses Mujina](#when-a-pool-refuses-mujina)).
- IPC: no template in 30 minutes recycles the session; the first template
  after connecting must come within 2 minutes.
- A template Mujina can't turn into work, or one that would not pay your
  address: that job is refused and the next one is tried.
- Templates with a version bit set in the BIP320 rolling range (13–28) are
  still mined: the bit is cleared from the base and the range rolled as
  usual (regtest's `testdummy` deployment signals on bit 28).

## Share difficulty on your own nodes

Share difficulty starts from the boards' declared hashrate; SRI's vardiff
then holds the share rate near `MUJINA_IPC_SHARES_PER_MINUTE` (BTC, default
18) or `MUJINA_BCH_SHARES_PER_MINUTE` (BCH, default the same). It only sets
how often the page sees shares: every share is checked against the network
target first, so a block is never missed.

## Settings

All in `/etc/mujina/mujina.env`; the page writes them, and re-reads the file
after each change.

| Key | Meaning |
|---|---|
| `MUJINA_LANES` | lanes that run: `pool`, `btc`, `bch`, comma separated (unset: every lane that is set up) |
| `MUJINA_DEFAULT_LANE` | lane for boards with no rule (unset: spread) |
| `MUJINA_BOARD_CHAINS` | `name-part=lane,...` |
| `MUJINA_CHAIN_FAILOVER_SECS` | move a board down the fallback chain after its lane has had no work this long (120; 0 = never) |
| `MUJINA_FALLBACK` | `off`: never fall back to lanes set up but not in use (default on) |
| `MUJINA_STRATUM_URL`, `_USER`, `_PASS`, `_COIN` | the pool |
| `MUJINA_STRATUM2_URL`, `_USER`, `_PASS`, `_COIN` | the backup pool (empty: none; coin defaults to the pool's) |
| `MUJINA_BTC_LINK` | `ipc`, `rpc` or `both` |
| `MUJINA_BTC_IPC_SOCKET` | Core's socket (`<datadir>/node.sock`) |
| `MUJINA_BTC_RPC_URL` | `http://127.0.0.1:8332` |
| `MUJINA_BTC_COOKIE` or `MUJINA_BTC_RPC_USER` + `_PASSWORD` | RPC login |
| `MUJINA_BTC_CONF`, `MUJINA_BTC_DATADIR` | where Core's config is (for the Bitcoin page) |
| `MUJINA_BTC_ADDRESS` | your Bitcoin address |
| `MUJINA_BCH_URL` | `bch+http://host:port` |
| `MUJINA_BCH_COOKIE` or `MUJINA_BCH_RPC_USER` + `_PASSWORD` | RPC login |
| `MUJINA_BCH_DATADIR` | BCHN's data folder (for the Bitcoin Cash page) |
| `MUJINA_BCH_ADDRESS` | your Bitcoin Cash address |
| `MUJINA_BCH_TEMPLATE_REFRESH` | seconds between fee refreshes (30) |
| `MUJINA_COINBASE_TAG` | coinbase text (empty) |
| `MUJINA_WORKER_NAME` | worker name (the machine's name) |
| `MUJINA_BITCOIN_CORE_VERSION` | IPC schema: `auto` or a Core major (30–32) |
| `MUJINA_IPC_FEE_THRESHOLD`, `MUJINA_IPC_MIN_INTERVAL` | a fresher IPC template when fees gain this many sats, at most this often (100 sats, 5 s; new blocks never wait) |
| `MUJINA_IPC_SHARES_PER_MINUTE`, `MUJINA_BCH_SHARES_PER_MINUTE` | share rate on your own nodes (18) |

`mujina-minerd --help` lists every setting.
