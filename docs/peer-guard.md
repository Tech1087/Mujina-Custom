# peer-guard (optional)

peer-guard keeps bad peers off the nodes Mujina mines to. It is **off by
default**; nothing about mining needs it. It is for nodes that accept
incoming peers (an open port 8333), where crawlers, spy nodes and other
chains' nodes take connection slots that real peers could use.

```bash
sudo mujinactl peer-guard on       # install and start (every 5 minutes)
sudo mujinactl peer-guard status   # what it has done
sudo mujinactl peer-guard off      # stop (its record is kept)
```

The web page's **Peers** card (Bitcoin and Bitcoin Cash pages) shows the
same record.

## What it does

Every 5 minutes (`peer-guard.timer`) it reads the linked nodes (from
`/etc/mujina/mujina.env`: the BTC and BCH lanes' RPC) and their logs, and
bans addresses through each node's own ban list (`setban`):

| Rule | Bans | For |
|---|---|---|
| `misbehaving` | a peer the node itself scored 100 and dropped (invalid headers or blocks, protocol abuse) | 7 days |
| `wrong_chain` | another chain's node on the same port and magic (eCash, BSV, …) | 30 days |
| `watch_subnet` | an address that connects from a published surveillance range (LinkingLion, b10c 2023), listed in its record | 1 year |
| `silent` | an incoming peer connected 4 h or more that never sent a header, block or transaction | 1 day |
| `listener` | an incoming peer connected 1 h or more that sent under 50 KB while taking 10× more (not light wallets, not block-relay-only peers) | 1 day |
| `crowding` | 3+ connections from one address, or 5+ addresses of one /24 (IPv6 /48) at once | 1 day |
| `churn` | one address connecting 4+ times in an hour | 1 day |
| `conn_flood` | an address the firewall rate limit cut off (only if you set `ufw limit` on the peer ports) | 1 day |
| `subnet` | a /24 (IPv6 /48) with 3+ banned addresses in 30 days | 30 days |

A repeat offender's ban is four times longer each time, up to a year. It
also disconnects automatic outgoing peers stuck more than 6 blocks behind
(12 on Bitcoin Cash) for an hour, so the node dials a fresh one (at most 2
per pass, never below 4 outgoing peers).

**Never banned**: private and local ranges, **this machine's own networks**
(read from its interfaces each run, so your LAN and, with IPv6, your
prefix are covered without being written anywhere), the node's good peers,
and anything in `never_ban`.

With `ufw` active, a banned `subnet` is also blocked at the firewall on that
node's peer port while the ban lasts, through `/usr/local/sbin/peer-guard-fw`,
which can only add or remove such a rule on the ports listed in
`/etc/peer-guard-fw.ports` (written by `mujinactl peer-guard on` from the
linked nodes' `port=`).

## Its record

`/var/lib/mujina/peer-guard/blacklist.json`: every ban with the address,
node, rule, evidence, count and end time; the rules (each can be turned
off); `never_ban`; `watch_subnets`. Remove a ban with:

```bash
sudo MUJINA_ENV_FILE=/etc/mujina/mujina.env PEER_GUARD_DIR=/var/lib/mujina/peer-guard \
  python3 /opt/mujina/current/deploy/peer-guard/peer-guard.py unban 203.0.113.5
```

It runs as root (it reads the nodes' cookies and logs and may add firewall
rules), with a read-only system except its own folder and ufw's.
