#!/usr/bin/env python3
"""peer-guard: keep bad peers off Bitcoin Core and Bitcoin Cash Node.

Every few minutes (peer-guard.timer) it looks at both nodes' peers and logs
and bans the addresses that earned it, through each node's own ban list
(`setban`), so they can't reconnect either way. Every decision is kept in
/var/lib/mujina/peer-guard/blacklist.json: the address, the node, why, the evidence,
how many times, and until when. A repeat offender's ban is four times longer
each time, up to a year.

What counts as bad (each rule can be switched off in blacklist.json):
  misbehaving    the node itself scored the peer 100 and dropped it
                 ("Misbehaving ... THRESHOLD EXCEEDED"): invalid headers or
                 blocks, protocol abuse.                       7 days
  wrong_chain    a peer of another chain sharing the port and magic (eCash,
                 BSV, ...): its headers fail a BCH checkpoint or
                 finalization, or its user agent says so.     30 days
  watch_subnet   an address in a known surveillance range (listed in
                 blacklist.json, from public research: LinkingLion, the
                 ranges LionLink Networks AS54098 announces, b10c 2023).
                 Only an address that connects is banned, not the range.
                                                                1 year
  silent         an incoming peer connected 4 h or more that never sent us a
                 header, a block or a transaction: a listener taking a slot
                 that could hold a node that relays blocks.     1 day
  listener       an incoming peer connected 1 h or more that has sent us
                 under 50 KB in all while taking 10x more: a crawler or spy
                 copying what we relay. Works on both nodes. Not a light
                 wallet (bitcoinj, Electron Cash, ...) and not a peer that
                 asked for no transactions (a block-relay-only link from
                 another node).                                 1 day
  crowding       one address holding 3 or more incoming connections at once,
                 or 5 or more addresses of one network (/24, IPv6 /48)
                 connected in at once: a slot flood. Each:      1 day
  churn          one address connecting in 4 or more times within an hour
                 (seen across passes).                          1 day
  conn_flood     the firewall cut an address off for opening 6 or more
                 connections to a node's port within 30 s (`ufw limit`,
                 if you set it on the nodes' peer ports; the
                 firewall's block lasts seconds, this ban a day). 1 day
  subnet         3 or more addresses of one network (/24, IPv6 /48) banned
                 on a node within 30 days, by any rule above: the whole
                 network is banned there (a crawler or spy network rotating
                 addresses). Never a network holding your own, never_ban,
                 a good peer or one you added.                  30 days
                 With subnet_firewall on (and the helper installed), the
                 network is also blocked at the firewall on that node's peer
                 port for as long as the ban lasts, so its connections never
                 reach the node; the block goes when the ban ends or is
                 lifted. Through /usr/local/sbin/peer-guard-fw (sudo), which
                 only ever adds or removes such a rule.
Not a ban:
  stale_out      an automatic outgoing peer more than 6 blocks behind our
                 tip (Bitcoin Cash: 12) for an hour, that delivered no block
                 in that hour: disconnected, and the node dials a fresh one.
                 Both nodes drop such peers themselves, except the few they
                 protect; this covers those. At most 2 a pass, and never
                 below 4 outgoing peers.
Bitcoin Core drops misbehaving peers by itself but doesn't log their
address (without debug=net), and forgets them at a restart; Bitcoin Cash
Node logs them. Bans by hand: `ban`, `unban`, `allow`.

Good peers: the outgoing peers that stay connected, keep up with the tip
and relay blocks and transactions are kept, best first, in
/var/lib/mujina/peer-guard/goodpeers.json (16 per node). After a node starts (a crash, a
restart, a reboot), or when it is down to fewer than 4 outgoing peers, the
next pass dials up to 8 of them that aren't connected (`addnode ... onetry`:
one try, nothing kept in the node's config). This comes on top of the 2
block-relay peers Bitcoin Core itself remembers (anchors.dat).

Never banned: your network, loopback, Tor/I2P/CJDNS peers (no IP to ban),
peers you added (addnode) or allowlisted, and addresses in never_ban. At most
20 new bans a run and 200 a day.

Concentration (a warning, never a ban): an eclipse attack works by owning
most of a node's peers, so each pass looks at where they come from. It warns
when two or more automatic outgoing peers share one network (/16, IPv6 /32:
both nodes pick at most one per network themselves, so that shouldn't
happen), when half the outgoing peers are in one provider (Core with an
asmap), when fewer than 4 outgoing peers are left half an hour after the
node started, and when half or more of 6+ incoming peers (or 8 at once) come
from one /16. A warning stays up until it hasn't shown for 15 minutes (a
count right at the line comes and goes from pass to pass); once it has shown
in two passes it shows in the console's Peers tab. It clears by
itself.

The report (/var/lib/mujina/peer-guard/peer-guard-report.json, rewritten every pass, and
`status`): bans per day and rule over 14 days, repeat offenders, the networks
and user agents banned most, the concentration warnings, and each node's
peers. The console's Peers section shows it.

  peer-guard.py run [--dry-run]     one pass (what the timer runs)
  peer-guard.py firewall [--clear]  the networks blocked at the firewall;
                                    --clear removes every such block
  peer-guard.py status [--json]     the report: bans by day and rule, repeat
                                    offenders, worst networks, concentration
  peer-guard.py ban IP [--node btc|bch|both] [--days N] [--reason TEXT]
  peer-guard.py unban IP [--node ...]
  peer-guard.py allow IP|SUBNET     never ban it (and lift a ban)
  peer-guard.py import BLACKLIST.json [GOODPEERS.json]
                                    take in another machine's record:
                                    its active bans, never_ban, watched ranges
                                    and good peers; nothing of yours is lost
  peer-guard.py up btc|bch          exit 0 if that node answers (for scripts)
"""

import argparse
import datetime as dt
import glob
import ipaddress
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

HOME = os.path.expanduser("~")
SETUP_DIR = os.environ.get("PEER_GUARD_DIR") or os.environ.get("SETUP_DIR") or "/var/lib/mujina/peer-guard"
# Which nodes, and how to reach them: the nodes linked in Mujina's web page.
ENV_FILE = os.environ.get("MUJINA_ENV_FILE", "/etc/mujina/mujina.env")
BLACKLIST = os.environ.get("PEER_GUARD_LIST", os.path.join(SETUP_DIR, "blacklist.json"))
STATE = os.environ.get("PEER_GUARD_STATE", os.path.join(SETUP_DIR, "state.json"))
GOODPEERS = os.environ.get("PEER_GUARD_GOOD", os.path.join(SETUP_DIR, "goodpeers.json"))
REPORT = os.environ.get("PEER_GUARD_REPORT", os.path.join(SETUP_DIR, "peer-guard-report.json"))
EVENTS_KEEP_S = 30 * 86400
REPORT_DAYS = 14
# Concentration warnings
CONC_OUT_SAME_NET = 2      # automatic outgoing peers in one /16 (/32)
CONC_OUT_ASN_SHARE = 0.5   # of outgoing peers in one AS (needs 4+ outgoing)
CONC_OUT_MIN = 4           # fewer outgoing than this, past the first half hour
CONC_IN_MIN = 6            # incoming peers before the share counts
CONC_IN_SHARE = 0.5        # of incoming peers in one /16
CONC_IN_SAME_NET = 8       # incoming peers in one /16, whatever the share
AUTO_OUT = ("outbound-full-relay", "block-relay-only")
GOOD_KEEP = 16             # kept per node
GOOD_MIN_CONN_S = 3600     # connected this long before it counts
GOOD_FORGET_S = 14 * 86400
GOOD_MAX_PING_S = 2.0
RECONNECT_N = 8
RECONNECT_UPTIME_S = 1800  # "just started": this soon after the node started
RECONNECT_LOW_OUT = 4

DAY = 86400
BAN_SECONDS = {"misbehaving": 7 * DAY, "wrong_chain": 30 * DAY, "watch_subnet": 365 * DAY, "silent": 1 * DAY,
               "crowding": 1 * DAY, "churn": 1 * DAY, "conn_flood": 1 * DAY, "subnet": 30 * DAY, "listener": 1 * DAY,
               "manual": 365 * DAY}
SUBNET_MIN_IPS = 3          # banned addresses of one /24 (/48) on a node ...
SUBNET_WINDOW_S = 30 * DAY  # ... within this long
CONC_CLEAR_S = 15 * 60      # a concentration warning clears after this long unseen
LISTENER_AFTER_S = 3600     # incoming this long ...
LISTENER_MAX_RECV = 50_000  # ... having sent us under this many bytes ...
LISTENER_RATIO = 10         # ... and taken this many times more
LIGHT_WALLET = re.compile(r"bitcoinj|wallet|electron|spv|bread|bitpay|neutrino", re.I)
STALE_LAG = {"btc": 6, "bch": 12}   # blocks behind our tip ...
STALE_HOLD_S = 3600                 # ... for this long, no block delivered meanwhile
STALE_MAX_PER_PASS = 2
STALE_MIN_OUT = 4                   # never drop below this many outgoing peers
DROPS_KEEP_S = 30 * DAY
FW_HELPER = os.environ.get("PEER_GUARD_FW", "/usr/local/sbin/peer-guard-fw")
CROWD_PER_IP = 3
CROWD_PER_NET = 5
CHURN_COUNT = 4
CHURN_WINDOW_S = 3600
MAX_BAN = 365 * DAY
REPEAT_FACTOR = 4
MAX_PER_RUN = 20
MAX_PER_DAY = 200
SILENT_AFTER_S = 4 * 3600
LOG_FIRST_READ = 5 * 1024 * 1024

ALWAYS_SAFE = [ipaddress.ip_network(n) for n in (
    "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "127.0.0.0/8", "169.254.0.0/16", "100.64.0.0/10",
    "::1/128", "fc00::/7", "fe80::/10")]



def local_networks():
    """This machine's own networks, read from its interfaces (`ip -j addr`):
    the LAN it sits on and, with IPv6, its global prefixes. Never banned,
    whatever addresses they use."""
    try:
        out = subprocess.run(["ip", "-j", "addr", "show"], capture_output=True, text=True, timeout=5).stdout
        ifaces = json.loads(out or "[]")
    except (OSError, ValueError, subprocess.SubprocessError):
        return []
    found = []
    for iface in ifaces:
        for a in iface.get("addr_info") or []:
            try:
                n = ipaddress.ip_network(f"{a['local']}/{a['prefixlen']}", strict=False)
            except (KeyError, ValueError):
                continue
            if n not in found:
                found.append(n)
    return found


_LOCAL = None


def safe_networks(bl):
    """Private ranges, this machine's own networks, and never_ban."""
    global _LOCAL
    if _LOCAL is None:
        _LOCAL = local_networks()
    return ALWAYS_SAFE + _LOCAL + nets(bl.get("never_ban", []))


# Headers that fail these are another chain's (eCash, BSV, ...) on BCH's port.
WRONG_CHAIN_REASONS = ("bad-fork-prior-to-checkpoint", "bad-header-finalization", "checkpoint mismatch")
WRONG_AGENT = {
    "bch": re.compile(r"bitcoin ?abc|ecash|bitcoin ?sv|/sv:|lotus|bitcoin ?xec", re.I),
    "btc": re.compile(r"bitcoin ?cash|bitcoin ?abc|ecash|bitcoin ?sv|bch ?unlimited|bchd|flowee|knuth", re.I),
}

DEFAULT_LIST = {
    "version": 1,
    "about": "peer-guard's record of banned peers (both nodes). Edit 'rules', 'never_ban' and "
             "'watch_subnets' to taste; 'entries' is the history. Remove a ban with: peer-guard.py unban IP",
    "rules": {"misbehaving": True, "wrong_chain": True, "watch_subnet": True, "silent": True,
              "crowding": True, "churn": True, "conn_flood": True, "subnet": True,
              "listener": True, "stale_out": True, "subnet_firewall": True},
    "never_ban": [],
    "watch_subnets": [
        {"subnet": "162.218.65.0/24", "why": "LinkingLion: links transactions to IPs (b10c, 2023)"},
        {"subnet": "209.222.252.0/24", "why": "LinkingLion: links transactions to IPs (b10c, 2023)"},
        {"subnet": "91.198.115.0/24", "why": "LinkingLion: links transactions to IPs (b10c, 2023)"},
        {"subnet": "2604:d500::/32", "why": "LinkingLion: links transactions to IPs (b10c, 2023)"},
    ],
    "entries": [],
}


def now_s():
    return int(dt.datetime.now(dt.timezone.utc).timestamp())


def iso(ts):
    return dt.datetime.fromtimestamp(ts, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def say(msg):
    print(msg, flush=True)


# ----- files -------------------------------------------------------------------

def load_json(path, default):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return json.loads(json.dumps(default))
    except (OSError, ValueError) as e:
        # A damaged list is kept aside, never silently overwritten.
        bad = f"{path}.damaged-{now_s()}"
        shutil.copy2(path, bad)
        say(f"WARNING {path} unreadable ({e}); kept as {bad}, starting a new one")
        return json.loads(json.dumps(default))


def save_json(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".peer-guard-")
    with os.fdopen(fd, "w") as f:
        json.dump(data, f, indent=2)
        f.write("\n")
    os.chmod(tmp, 0o644)
    os.replace(tmp, path)


def load_list():
    bl = load_json(BLACKLIST, DEFAULT_LIST)
    for k, v in DEFAULT_LIST.items():
        bl.setdefault(k, json.loads(json.dumps(v)))
    for k, v in DEFAULT_LIST["rules"].items():
        bl["rules"].setdefault(k, v)
    return bl


# ----- nodes -------------------------------------------------------------------

def mujina_env():
    """Mujina's settings (KEY=value lines; the last one wins, as in systemd)."""
    out = {}
    try:
        for line in open(ENV_FILE):
            m = re.match(r"\s*([A-Z0-9_]+)\s*=\s*(.*?)\s*$", line)
            if m and not line.lstrip().startswith("#"):
                v = m.group(2)
                if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
                    v = v[1:-1]
                out[m.group(1)] = v
    except OSError:
        pass
    return out


class Rpc:
    """JSON-RPC to a node, with its cookie (re-read every call) or a login."""

    def __init__(self, url, cookie=None, user=None, password=None):
        self.url, self.cookie, self.user, self.password = url.rstrip("/") + "/", cookie, user, password

    def __call__(self, method, *params):
        import base64
        import urllib.request
        if self.user:
            cred = f"{self.user}:{self.password or ''}"
        else:
            with open(self.cookie) as f:
                cred = f.read().strip()
        req = urllib.request.Request(self.url, data=json.dumps(
            {"jsonrpc": "1.0", "id": "peer-guard", "method": method, "params": list(params)}).encode(),
            headers={"Content-Type": "application/json",
                     "Authorization": "Basic " + base64.b64encode(cred.encode()).decode()})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(req, timeout=30) as r:
                body = json.load(r)
        except urllib.error.HTTPError as e:
            try:
                body = json.load(e)
            except ValueError:
                raise RuntimeError(f"{method}: HTTP {e.code}")
        if body.get("error"):
            raise RuntimeError(body["error"].get("message", f"{method} failed"))
        return body.get("result")


def conf_port(conf, default):
    """The node's peer port: the last port= in its conf, else the default."""
    port = default
    try:
        for line in open(conf):
            m = re.match(r"\s*port\s*=\s*(\d+)", line)
            if m:
                port = int(m.group(1))
    except OSError:
        pass
    return port


class Node:
    def __init__(self, key, name, rpc, log, port=8333):
        self.key, self.name, self.call, self.log, self.port = key, name, rpc, log, port

    def rpc(self, *args):
        # Arguments arrive as the command line would give them: numbers and
        # JSON as text. Turn them back into values for JSON-RPC.
        vals = []
        for a in args[1:]:
            if isinstance(a, str):
                try:
                    a = json.loads(a)
                except ValueError:
                    pass
            vals.append(a)
        return self.call(args[0], *vals)

    def up(self):
        try:
            self.rpc("getblockcount")
        except Exception:
            return False
        # The node's own word for where its log is (a -debuglogfile, a
        # chain subfolder); the datadir's debug.log otherwise.
        try:
            lp = self.rpc("getrpcinfo").get("logpath")
            if lp and os.path.isfile(lp):
                self.log = lp
        except Exception:
            pass
        return True


def _node(env, key, name, url, prefix, datadir):
    if not url:
        return None
    cookie, user = env.get(f"{prefix}_COOKIE"), env.get(f"{prefix}_RPC_USER")
    if not cookie and not user:
        return None
    conf = env.get(f"{prefix}_CONF") or (os.path.join(datadir, "bitcoin.conf") if datadir else "")
    log = os.path.join(datadir, "debug.log") if datadir else ""
    return Node(key, name, Rpc(url, cookie, user, env.get(f"{prefix}_RPC_PASSWORD")), log,
                conf_port(conf, 8333) if conf else 8333)


def nodes():
    """The nodes Mujina is linked to (Settings -> Mining source). A node
    linked over IPC only has no RPC here and is left alone."""
    env, out = mujina_env(), []
    lanes = [x.strip() for x in env.get("MUJINA_LANES", "pool,btc,bch").split(",")]
    if "btc" in lanes:
        d = env.get("MUJINA_BTC_DATADIR") or os.path.dirname(env.get("MUJINA_BTC_CONF", "")) or ""
        n = _node(env, "btc", "Bitcoin Core", env.get("MUJINA_BTC_RPC_URL"), "MUJINA_BTC", d)
        if n:
            out.append(n)
    if "bch" in lanes:
        url = env.get("MUJINA_BCH_URL", "").replace("bch+", "", 1)
        n = _node(env, "bch", "Bitcoin Cash Node", url, "MUJINA_BCH", env.get("MUJINA_BCH_DATADIR", ""))
        if n:
            out.append(n)
    return out


# ----- addresses -----------------------------------------------------------------

def split_addr(addr):
    """'1.2.3.4:8333' / '[2001:db8::1]:8333' -> ip object, or None (onion etc.)."""
    a = addr.strip()
    if a.startswith("["):
        host = a[1:a.index("]")]
    elif a.count(":") == 1:
        host = a.split(":")[0]
    else:
        host = a
    try:
        return ipaddress.ip_address(host)
    except ValueError:
        return None


def nets(items):
    out = []
    for n in items:
        try:
            out.append(ipaddress.ip_network(n if isinstance(n, str) else n["subnet"], strict=False))
        except (ValueError, KeyError, TypeError):
            pass
    return out


def protected(ip, bl):
    return any(ip in n for n in safe_networks(bl))


def watched(ip, bl):
    for w in bl.get("watch_subnets", []):
        try:
            if ip in ipaddress.ip_network(w["subnet"], strict=False):
                return w
        except (ValueError, KeyError, TypeError):
            pass
    return None


# ----- the record -------------------------------------------------------------------

def find_entry(bl, ip, node):
    for e in bl["entries"]:
        if e["ip"] == ip and e["node"] == node:
            return e
    return None


def norm_net(a):
    """'1.2.3.4', '1.2.3.4/32' -> '1.2.3.4/32'; '1.2.3.0/24' stays: one spelling to compare."""
    try:
        return str(ipaddress.ip_network(a, strict=False))
    except ValueError:
        return a


def parse_iso(s):
    try:
        return int(dt.datetime.strptime(s, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc).timestamp())
    except (TypeError, ValueError):
        return None


def active(e, t):
    return e.get("banned_until", 0) > t and not e.get("lifted")


# ----- one pass ---------------------------------------------------------------------

class Pass:
    def __init__(self, bl, state, dry):
        self.bl, self.state, self.dry = bl, state, dry
        self.t = now_s()
        self.new_bans = 0
        self.covered = 0
        day = state.setdefault("day", {"date": "", "bans": 0})
        today = iso(self.t)[:10]
        if day["date"] != today:
            day.update(date=today, bans=0)
        self.day = day

    def covering(self, node, ips):
        """The whole-network ban on this node that already covers this address, if any."""
        if "/" in ips:
            return None
        try:
            ip = ipaddress.ip_address(ips)
        except ValueError:
            return None
        for e in self.bl["entries"]:
            if e["node"] == node.key and "/" in e["ip"] and active(e, self.t):
                try:
                    if ip in ipaddress.ip_network(e["ip"], strict=False):
                        return e
                except ValueError:
                    continue
        return None

    def ban(self, node, ip, why_class, reason, evidence, subver="", seconds=None):
        ips = str(ip)
        e = find_entry(self.bl, ips, node.key)
        if e and active(e, self.t):
            e["last_seen"] = iso(self.t)
            return False
        # Already banned with its whole network: nothing to do, and it mustn't
        # use up the day's bans (on 11-28 and 11-29 addresses of the three
        # banned /24s, retrying against the firewall, used all 200).
        net = self.covering(node, ips)
        if net:
            net["last_seen"] = iso(self.t)
            net["covered_hits"] = net.get("covered_hits", 0) + 1
            self.covered += 1
            return False
        if self.new_bans >= MAX_PER_RUN or self.day["bans"] >= MAX_PER_DAY:
            say(f"LIMIT {node.key} {ips}: ban limit reached ({MAX_PER_RUN} a run, {MAX_PER_DAY} a day); next run")
            return False
        times = (e["times"] + 1) if e else 1
        secs = seconds or min(BAN_SECONDS[why_class] * REPEAT_FACTOR ** (times - 1), MAX_BAN)
        until = self.t + secs
        verb = "WOULD BAN" if self.dry else "BAN"
        say(f"{verb} {node.key} {ips} for {secs // DAY or 1} d ({why_class}, time {times}): {reason}")
        if not self.dry:
            try:
                node.rpc("setban", ips, "add", until, "true")
            except RuntimeError as err:
                if "already banned" not in str(err).lower():
                    say(f"ERROR {node.key} setban {ips}: {err}")
                    return False
            # (setban also drops the peer if it is connected)
            rec = e or {"ip": ips, "node": node.key, "first_seen": iso(self.t), "times": 0}
            rec.update(times=times, reason=reason, rule=why_class, evidence=evidence[:300],
                       last_seen=iso(self.t), banned_at=iso(self.t), banned_until=until,
                       banned_until_iso=iso(until), lifted=False)
            if subver:
                rec["subver"] = subver[:120]
            if not e:
                self.bl["entries"].append(rec)
            self.day["bans"] += 1
            self.state.setdefault("events", []).append([self.t, node.key, ips, why_class])
        self.new_bans += 1
        return True

    # Log lines where the node itself gave up on a peer.
    MISBEHAVING = re.compile(r"Misbehaving:?\s")
    ADDR = re.compile(r"(\d{1,3}(?:\.\d{1,3}){3}:\d+|\[[0-9a-fA-F:]+\]:\d+)")

    def read_log(self, node):
        offs = self.state.setdefault("logs", {})
        o = offs.get(node.key, {})
        try:
            st = os.stat(node.log)
        except OSError:
            return []
        if not o:
            start = max(0, st.st_size - LOG_FIRST_READ)  # first run: the recent part
        elif o.get("ino") != st.st_ino or st.st_size < o.get("pos", 0):
            start = 0  # a new or shrunk log (the node trims it at a start)
        else:
            start = o["pos"]
        lines = []
        with open(node.log, "rb") as f:
            if start:
                f.seek(start - 1)
                if f.read(1) != b"\n":
                    f.readline()  # started inside a line: skip the rest of it
            else:
                f.seek(0)
            for raw in f:
                if b"Misbehaving" in raw:
                    lines.append(raw.decode("utf-8", "replace").rstrip())
            pos = f.tell()
        if not self.dry:
            offs[node.key] = {"ino": st.st_ino, "pos": pos}
        return lines

    def from_log(self, node):
        if not (self.bl["rules"].get("misbehaving") or self.bl["rules"].get("wrong_chain")):
            return
        for line in self.read_log(node):
            if not ("THRESHOLD EXCEEDED" in line or "-> 100)" in line or "(100)" in line):
                continue
            m = self.ADDR.search(line.split("Misbehaving", 1)[1])
            ip = split_addr(m.group(1)) if m else None
            if not ip or protected(ip, self.bl):
                continue
            r = re.search(r"reason:\s*(\S+)", line)
            reason = r.group(1) if r else line.split("Misbehaving", 1)[1].strip()[:80]
            wrong = any(w in line for w in WRONG_CHAIN_REASONS)
            cls = "wrong_chain" if wrong else "misbehaving"
            if not self.bl["rules"].get(cls):
                continue
            what = "another chain's headers" if wrong else "the node dropped it"
            self.ban(node, ip, cls, f"{what}: {reason}", line)

    def from_peers(self, node):
        try:
            peers = node.rpc("getpeerinfo")
        except RuntimeError as e:
            say(f"ERROR {node.key} getpeerinfo: {e}")
            return
        rules = self.bl["rules"]
        for p in peers:
            ip = split_addr(p.get("addr", ""))
            if not ip or protected(ip, self.bl):
                continue
            if p.get("permissions") or p.get("whitelisted") or p.get("connection_type") in ("manual",) or p.get("addnode"):
                continue
            sub = p.get("subver", "")
            inbound = bool(p.get("inbound"))
            w = watched(ip, self.bl)
            if w and rules.get("watch_subnet"):
                self.ban(node, ip, "watch_subnet", f"in {w['subnet']}: {w.get('why', 'watched range')}",
                         f"{p.get('addr')} {sub}", sub)
                continue
            if rules.get("wrong_chain") and WRONG_AGENT[node.key].search(sub):
                self.ban(node, ip, "wrong_chain", f"another chain's node: {sub}", f"{p.get('addr')} {sub}", sub)
                continue
            score = p.get("banscore")
            if rules.get("misbehaving") and isinstance(score, (int, float)) and score >= 50:
                self.ban(node, ip, "misbehaving", f"ban score {score}", f"{p.get('addr')} {sub} banscore={score}", sub)
                continue
            # Only where the node reports all three (BCHN may not).
            has = all(k in p for k in ("last_block", "last_transaction", "synced_headers", "conntime"))
            if (rules.get("silent") and inbound and has
                    and self.t - p["conntime"] >= SILENT_AFTER_S
                    and not p.get("last_block") and not p.get("last_transaction")
                    and p["synced_headers"] in (-1, None)):
                hours = (self.t - p["conntime"]) // 3600
                self.ban(node, ip, "silent", f"incoming for {hours} h without a header, block or transaction",
                         f"{p.get('addr')} {sub} conn {hours} h", sub)
                continue
            recv, sent = p.get("bytesrecv"), p.get("bytessent")
            if (rules.get("listener") and inbound and isinstance(recv, int) and isinstance(sent, int)
                    and self.t - p.get("conntime", self.t) >= LISTENER_AFTER_S
                    and recv < LISTENER_MAX_RECV and sent >= LISTENER_RATIO * max(recv, 1)
                    and p.get("relaytxes", True) is not False
                    and not p.get("last_block") and not p.get("last_transaction")
                    and (p.get("synced_headers") in (-1, None))
                    and not LIGHT_WALLET.search(sub)):
                mins = (self.t - p["conntime"]) // 60
                self.ban(node, ip, "listener",
                         f"incoming {mins // 60} h {mins % 60} min: sent us {recv / 1000:.0f} KB, took {sent / 1000:.0f} KB",
                         f"{p.get('addr')} {sub} recv={recv} sent={sent}", sub)

    def connection_spam(self, node, peers):
        """Slot floods and reconnect loops among incoming peers."""
        rules = self.bl["rules"]
        inbound = []
        for p in peers:
            ip = split_addr(p.get("addr", ""))
            if (p.get("inbound") and ip and not protected(ip, self.bl)
                    and not p.get("permissions") and not p.get("whitelisted")):
                inbound.append((ip, p))
        if rules.get("crowding"):
            per_ip, per_net = {}, {}
            for ip, p in inbound:
                per_ip.setdefault(ip, []).append(p)
                net = ipaddress.ip_network(f"{ip}/{24 if ip.version == 4 else 48}", strict=False)
                per_net.setdefault(net, set()).add(ip)
            for ip, ps in per_ip.items():
                if len(ps) >= CROWD_PER_IP:
                    self.ban(node, ip, "crowding", f"{len(ps)} incoming connections at once",
                             f"{ip} x{len(ps)} {ps[0].get('subver', '')}", ps[0].get("subver", ""))
            for net, ips in per_net.items():
                n = len(ips)
                if n >= CROWD_PER_NET:
                    for ip in ips:
                        self.ban(node, ip, "crowding", f"{n} addresses of {net} connected in at once",
                                 f"{net}: {', '.join(sorted(map(str, ips)))[:200]}", per_ip[ip][0].get("subver", ""))
        if rules.get("churn"):
            seen = self.state.setdefault("conns", {}).setdefault(node.key, {})
            for ip, p in inbound:
                ct = p.get("conntime")
                if ct is None:
                    continue
                lst = seen.setdefault(str(ip), [])
                if ct not in lst:
                    lst.append(ct)
            for ips in list(seen):
                seen[ips] = [c for c in seen[ips] if self.t - c <= CHURN_WINDOW_S]
                if not seen[ips]:
                    del seen[ips]
                elif len(seen[ips]) >= CHURN_COUNT:
                    self.ban(node, ipaddress.ip_address(ips), "churn",
                             f"connected {len(seen[ips])} times within an hour", f"{ips} conntimes {seen[ips]}")
                    del seen[ips]

    UFW_BLOCK = re.compile(r"\[UFW LIMIT BLOCK\].*?\bSRC=(\S+).*?\bPROTO=TCP\b.*?\bDPT=(\d+)")

    def from_firewall(self, nodes_by_port):
        """Addresses ufw's connection limit cut off, since the last pass."""
        if not self.bl["rules"].get("conn_flood") or not nodes_by_port:
            return
        since = self.state.get("fw_since", self.t - 600)
        try:
            out = subprocess.run(["journalctl", "-k", "-q", "--no-pager", "-o", "cat", "--since", f"@{since}"],
                                 capture_output=True, text=True, timeout=30).stdout
        except (OSError, subprocess.SubprocessError):
            return
        hits = {}
        for line in out.splitlines():
            m = self.UFW_BLOCK.search(line)
            if m and int(m.group(2)) in nodes_by_port:
                hits.setdefault((m.group(1), int(m.group(2))), []).append(line)
        for (src, port), lines in hits.items():
            try:
                ip = ipaddress.ip_address(src)
            except ValueError:
                continue
            if protected(ip, self.bl):
                continue
            node = nodes_by_port[port]
            self.ban(node, ip, "conn_flood", f"firewall cut it off {len(lines)} time(s) for connection flooding port {port}",
                     lines[-1])
        if not self.dry:
            self.state["fw_since"] = self.t

    def subnets(self, node, peers, good):
        """Ban a whole /24 (/48) once 3 of its addresses were banned on this node within 30 days."""
        if not self.bl["rules"].get("subnet"):
            return
        groups = {}
        for e in self.bl["entries"]:
            if e["node"] != node.key or e.get("rule") in ("subnet", "manual") or e.get("lifted") or "/" in e["ip"]:
                continue
            ts = parse_iso(e.get("banned_at"))
            if ts is None or self.t - ts > SUBNET_WINDOW_S:
                continue
            try:
                ip = ipaddress.ip_address(e["ip"])
            except ValueError:
                continue
            net = ipaddress.ip_network(f"{ip}/{24 if ip.version == 4 else 48}", strict=False)
            g = groups.setdefault(str(net), {"net": net, "ips": set(), "rules": {}, "agents": {}})
            g["ips"].add(e["ip"])
            g["rules"][e.get("rule", "?")] = g["rules"].get(e.get("rule", "?"), 0) + 1
            if e.get("subver"):
                g["agents"][e["subver"]] = g["agents"].get(e["subver"], 0) + 1
        for key, g in sorted(groups.items()):
            if len(g["ips"]) < SUBNET_MIN_IPS:
                continue
            e = find_entry(self.bl, key, node.key)
            if e and (active(e, self.t) or e.get("lifted")):
                continue  # banned already, or you lifted it (unban): left alone
            why_not = self.net_protected(g["net"], node, peers, good)
            if why_not:
                if not self.state.setdefault("subnet_skips", {}).get(f"{node.key}:{key}"):
                    say(f"SKIP {node.key} {key}: {len(g['ips'])} of its addresses banned, but it holds {why_not}")
                    if not self.dry:
                        self.state["subnet_skips"][f"{node.key}:{key}"] = iso(self.t)
                continue
            rules = ", ".join(f"{r} {n}" for r, n in sorted(g["rules"].items()))
            agent = max(g["agents"], key=g["agents"].get) if g["agents"] else ""
            self.ban(node, key, "subnet", f"{len(g['ips'])} of its addresses banned within 30 days ({rules})",
                     " ".join(sorted(g["ips"])), agent)

    def stale_outbound(self, node, peers):
        """Disconnect (not ban) automatic outgoing peers stuck behind our tip."""
        lagging = self.state.setdefault("lagging", {})
        mine = {k: v for k, v in lagging.items() if k.startswith(node.key + ":")}
        if not self.bl["rules"].get("stale_out"):
            return
        try:
            tip = int(node.rpc("getblockcount"))
        except (RuntimeError, ValueError):
            return
        auto = [p for p in peers if not p.get("inbound") and not p.get("addnode") and not p.get("permissions")
                and p.get("connection_type", "outbound-full-relay") in AUTO_OUT]
        out_n = len(auto)
        seen, dropped = set(), 0
        for p in sorted(auto, key=lambda p: -1 if p.get("synced_headers") is None else p["synced_headers"]):
            key = f"{node.key}:{p['addr']}"
            h = p.get("synced_headers")
            h = -1 if h is None else h
            lag = tip - h if h >= 0 else None
            if self.t - p.get("conntime", self.t) < STALE_HOLD_S or (lag is not None and lag <= STALE_LAG[node.key]):
                continue
            if p.get("last_block") and self.t - p["last_block"] < STALE_HOLD_S:
                continue
            seen.add(key)
            since = mine.get(key) or self.t
            if not self.dry:
                lagging[key] = since
            if self.t - since < STALE_HOLD_S:
                continue
            what = f"{lag} blocks behind" if lag is not None else "no block header from it"
            mins = (self.t - since) // 60
            if dropped >= STALE_MAX_PER_PASS:
                break
            if out_n - 1 < STALE_MIN_OUT:
                say(f"KEEP {node.key} {p['addr']}: {what} for {mins} min, but only {out_n} outgoing peers")
                break
            if self.dry:
                say(f"WOULD DROP {node.key} {p['addr']}: {what} for {mins} min, no block from it (not banned)")
            else:
                try:
                    node.rpc("disconnectnode", p["addr"])
                except RuntimeError as e:
                    say(f"ERROR {node.key} disconnectnode {p['addr']}: {e}")
                    continue
                say(f"DROP {node.key} {p['addr']}: {what} for {mins} min, no block from it; "
                    f"the node dials a fresh peer (not banned) {p.get('subver', '')[:40]}")
                self.state.setdefault("drops", []).append([self.t, node.key, p["addr"], what, p.get("subver", "")[:60]])
                lagging.pop(key, None)
            dropped += 1
            out_n -= 1
        if not self.dry:
            for k in mine:
                if k not in seen:
                    lagging.pop(k, None)

    def net_protected(self, net, node, peers, good):
        """What in this network must not be banned, or None."""
        for n in safe_networks(self.bl):
            if n.version == net.version and net.overlaps(n):
                return f"never_ban/your network {n}"
        for g in good.get(node.key) or []:
            ip = split_addr(g.get("addr", ""))
            if ip and ip in net:
                return f"good peer {g.get('addr')}"
        for p in peers or []:
            ip = split_addr(p.get("addr", ""))
            if ip and ip in net and (p.get("permissions") or p.get("whitelisted") or p.get("addnode")
                                     or p.get("connection_type") == "manual"):
                return f"a peer you added or allowed ({p.get('addr')})"
        return None

    def reconcile(self, node):
        """Put back bans the node lost (a deleted ban list, a new datadir)."""
        try:
            listed = {norm_net(b["address"]) for b in node.rpc("listbanned")}
        except RuntimeError:
            return
        nets_listed = []
        for a in listed:
            try:
                n = ipaddress.ip_network(a, strict=False)
            except ValueError:
                continue
            if n.num_addresses > 1:
                nets_listed.append(n)

        def held(a):
            """Listed itself, or inside a listed network (the node keeps no
            separate ban for an address its network ban covers)."""
            if norm_net(a) in listed:
                return True
            try:
                ip = ipaddress.ip_address(a)
            except ValueError:
                return False
            return any(ip in n for n in nets_listed if n.version == ip.version)

        for e in self.bl["entries"]:
            if e["node"] != node.key or not active(e, self.t) or held(e["ip"]):
                continue
            if self.dry:
                say(f"WOULD RE-BAN {node.key} {e['ip']} (missing from the node's list)")
                continue
            try:
                node.rpc("setban", e["ip"], "add", e["banned_until"], "true")
                say(f"RE-BAN {node.key} {e['ip']} until {e['banned_until_iso']} (missing from the node's list)")
            except RuntimeError as err:
                if "already banned" not in str(err).lower():
                    say(f"ERROR {node.key} re-ban {e['ip']}: {err}")


# ----- good peers ------------------------------------------------------------------

def good_score(p, t):
    """Hours connected (to 3 days), plus a day's worth for having relayed a
    block in the last day and half that for a transaction in the last hour,
    less 1 per 100 ms of ping."""
    score = min((t - p.get("conntime", t)) / 3600, 72)
    if p.get("last_block") and t - p["last_block"] < 86400:
        score += 24
    if p.get("last_transaction") and t - p["last_transaction"] < 3600:
        score += 12
    ping = p.get("minping") or p.get("pingtime") or 0
    return round(score - ping * 10, 1)


def update_good(good, node, peers, bl, t):
    """Fold this pass's well-behaved outgoing peers into the good list."""
    try:
        tip = int(node.rpc("getblockcount"))
    except (RuntimeError, ValueError):
        return
    lst = good.setdefault(node.key, [])
    by = {g["addr"]: g for g in lst}
    for p in peers:
        if p.get("inbound"):
            continue  # an incoming peer's port is not one we can dial
        if p.get("connection_type") in ("manual", "feeler", "addr-fetch"):
            continue
        ip = split_addr(p.get("addr", ""))
        if not ip or any(active(e, t) for e in bl["entries"] if e["ip"] == str(ip) and e["node"] == node.key):
            continue
        if t - p.get("conntime", t) < GOOD_MIN_CONN_S:
            continue
        if (p.get("synced_blocks") if p.get("synced_blocks") is not None else -1) < tip - 2:
            continue
        ping = p.get("minping") or p.get("pingtime")
        if ping is not None and ping > GOOD_MAX_PING_S:
            continue
        g = by.get(p["addr"]) or {"addr": p["addr"], "node": node.key, "first_seen": iso(t)}
        g.update(last_seen=iso(t), last_seen_ts=t, score=good_score(p, t), subver=p.get("subver", "")[:80],
                 hours_connected=round((t - p.get("conntime", t)) / 3600, 1),
                 ping_ms=round(ping * 1000) if ping is not None else None,
                 kind=p.get("connection_type", "outbound"))
        if p.get("last_block"):
            g["last_block"] = iso(p["last_block"])
        by[p["addr"]] = g
    keep = [g for g in by.values() if t - g.get("last_seen_ts", 0) <= GOOD_FORGET_S
            and not any(active(e, t) for e in bl["entries"] if e["node"] == node.key and e["ip"] == str(split_addr(g["addr"])))]
    keep.sort(key=lambda g: (-g.get("score", 0), g["addr"]))
    good[node.key] = keep[:GOOD_KEEP]


def reconnect(good, state, node, peers, dry, t):
    """After the node started, or with few outgoing peers: dial good ones."""
    try:
        up = int(node.rpc("uptime"))
    except (RuntimeError, ValueError):
        return
    started = t - up
    rec = state.setdefault("reconnected", {})
    outgoing = sum(1 for p in peers if not p.get("inbound"))
    fresh = up < RECONNECT_UPTIME_S and abs(rec.get(node.key, 0) - started) > 120
    low = outgoing < RECONNECT_LOW_OUT and t - state.get("low_at", {}).get(node.key, 0) > 1800
    if not (fresh or low):
        return
    have = {p.get("addr") for p in peers}
    picks = [g for g in good.get(node.key, []) if g["addr"] not in have][:RECONNECT_N]
    why = f"node started {up // 60} min ago" if fresh else f"only {outgoing} outgoing peers"
    if not picks:
        say(f"RECONNECT {node.key}: {why}, but no good peers on record yet")
    for g in picks:
        verb = "WOULD DIAL" if dry else "DIAL"
        say(f"{verb} {node.key} {g['addr']} ({why}; good peer, score {g.get('score')})")
        if not dry:
            try:
                node.rpc("addnode", g["addr"], "onetry")
            except RuntimeError as e:
                say(f"ERROR {node.key} addnode {g['addr']}: {e}")
    if not dry:
        if fresh:
            rec[node.key] = started
        if low:
            state.setdefault("low_at", {})[node.key] = t


# ----- concentration ---------------------------------------------------------------

def netgroup(ip):
    return str(ipaddress.ip_network(f"{ip}/{16 if ip.version == 4 else 32}", strict=False))


def concentration(node, peers, uptime, t):
    """Where a node's peers come from, and the warnings that earns."""
    out, inn = [], []
    for p in peers:
        ip = split_addr(p.get("addr", ""))
        if not ip or ip.is_private or ip.is_loopback:
            continue
        if p.get("inbound"):
            inn.append((ip, p))
        elif p.get("addnode") or p.get("connection_type") in ("manual", "feeler", "addr-fetch"):
            continue  # dialled by hand or by peer-guard, or a short probe
        elif p.get("connection_type", "outbound-full-relay") in AUTO_OUT:
            out.append((ip, p))

    def groups(lst, key):
        g = {}
        for ip, p in lst:
            k = key(ip, p)
            if k is not None:
                g.setdefault(k, []).append(str(ip))
        return sorted(g.items(), key=lambda kv: (-len(kv[1]), kv[0]))

    out_net = groups(out, lambda ip, p: netgroup(ip))
    in_net = groups(inn, lambda ip, p: netgroup(ip))
    out_as = groups(out, lambda ip, p: f"AS{p['mapped_as']}" if p.get("mapped_as") else None)
    warns = []

    def warn(key, text):
        warns.append({"key": f"{node.key}:{key}", "node": node.key, "text": text})

    for net, ips in out_net:
        if len(ips) >= CONC_OUT_SAME_NET:
            warn(f"out-net:{net}", f"{len(ips)} of {len(out)} outgoing peers in {net} ({', '.join(ips[:4])})")
    if len(out) >= 4 and out_as and len(out_as[0][1]) >= CONC_OUT_ASN_SHARE * len(out):
        a, ips = out_as[0]
        warn(f"out-as:{a}", f"{len(ips)} of {len(out)} outgoing peers in {a}")
    if uptime is not None and uptime >= RECONNECT_UPTIME_S and len(out) < CONC_OUT_MIN:
        warn("out-few", f"only {len(out)} outgoing peer(s) {uptime // 3600} h after the node started")
    if in_net:
        net, ips = in_net[0]
        if (len(inn) >= CONC_IN_MIN and len(ips) >= CONC_IN_SHARE * len(inn)) or len(ips) >= CONC_IN_SAME_NET:
            warn(f"in-net:{net}", f"{len(ips)} of {len(inn)} incoming peers from {net}")
    return {
        "out": {"n": len(out), "networks": len(out_net), "top": [[k, len(v)] for k, v in out_net[:5]],
                "providers": [[k, len(v)] for k, v in out_as[:5]]},
        "in": {"n": len(inn), "networks": len(in_net), "top": [[k, len(v)] for k, v in in_net[:5]]},
        "warnings": warns,
    }


def track_warnings(state, warns, t, dry):
    """Keep each warning while it shows up, and for 15 min after it last did (a count
    sitting at the line comes and goes from pass to pass); log new and cleared ones.
    `passes` counts the passes it showed up in: the console alerts from the second."""
    prev = state.get("conc", {})
    cur = {}
    for w in warns:
        old = prev.get(w["key"])
        cur[w["key"]] = {"since": old["since"] if old else iso(t), "passes": (old.get("passes", 1) + 1) if old else 1,
                         "last_seen": t, "now": True, "text": w["text"], "node": w["node"]}
        w.update(since=cur[w["key"]]["since"], passes=cur[w["key"]]["passes"])
        if not old:
            say(f"WARN {w['node']} concentration: {w['text']}")
    for k, old in prev.items():
        if k in cur:
            continue
        if t - old.get("last_seen", 0) < CONC_CLEAR_S:
            cur[k] = dict(old, now=False)
        else:
            say(f"CLEAR {old.get('node', '?')} concentration: {old.get('text', k)} "
                f"(since {old.get('since')}, seen in {old.get('passes', 1)} pass(es))")
    if not dry:
        state["conc"] = cur
    return warns


# ----- the report ----------------------------------------------------------------------

def seed_events(bl, state):
    """A record from before the event log: one event per entry's last ban."""
    if "events" in state:
        return
    ev = []
    for e in bl["entries"]:
        try:
            ts = int(dt.datetime.strptime(e["banned_at"], "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc).timestamp())
        except (KeyError, ValueError):
            continue
        ev.append([ts, e["node"], e["ip"], e.get("rule", "?")])
    state["events"] = sorted(ev)


def net_of(ips):
    try:
        ip = ipaddress.ip_address(ips)
    except ValueError:
        return ips
    return str(ipaddress.ip_network(f"{ip}/{24 if ip.version == 4 else 48}", strict=False))


def build_report(bl, state, good, nodes_info, t):
    events = [e for e in state.get("events", []) if t - e[0] <= EVENTS_KEEP_S]
    days = []
    for i in range(REPORT_DAYS - 1, -1, -1):
        d = iso(t - i * DAY)[:10]
        row = {"date": d, "btc": {}, "bch": {}, "total": 0}
        for ts, node, _ip, rule in events:
            if iso(ts)[:10] == d and node in ("btc", "bch"):
                row[node][rule] = row[node].get(rule, 0) + 1
                row["total"] += 1
        days.append(row)
    by_rule = {}
    for ts, node, _ip, rule in events:
        by_rule.setdefault(rule, {"btc": 0, "bch": 0})
        if node in ("btc", "bch"):
            by_rule[rule][node] += 1
    entries = bl["entries"]
    repeat = sorted((e for e in entries if e.get("times", 1) >= 2),
                    key=lambda e: (-e.get("times", 1), e.get("banned_at", "")), reverse=False)[:15]
    nets = {}
    for e in entries:
        n = nets.setdefault(net_of(e["ip"]), {"net": net_of(e["ip"]), "ips": set(), "bans": 0, "rules": {}, "nodes": set(),
                                               "active": 0, "whole": set()})
        if "/" in e["ip"]:
            if active(e, t):
                n["whole"].add(e["node"])
                if e.get("firewall"):
                    n["fw"] = True
            n["since_whole"] = n.get("since_whole", 0) + e.get("covered_hits", 0)
        else:
            n["ips"].add(e["ip"])
        n["bans"] += e.get("times", 1)
        n["rules"][e.get("rule", "?")] = n["rules"].get(e.get("rule", "?"), 0) + 1
        n["nodes"].add(e["node"])
        n["active"] += 1 if active(e, t) else 0
    worst_nets = sorted(nets.values(), key=lambda n: (-len(n["ips"]), -n["bans"], n["net"]))[:12]
    agents = {}
    for e in entries:
        sv = (e.get("subver") or "").strip()
        if sv:
            a = agents.setdefault(sv, {"subver": sv, "ips": 0, "rules": {}})
            a["ips"] += 1
            a["rules"][e.get("rule", "?")] = a["rules"].get(e.get("rule", "?"), 0) + 1
    worst_agents = sorted(agents.values(), key=lambda a: (-a["ips"], a["subver"]))[:8]
    act = [e for e in entries if active(e, t)]
    per_node = {}
    for key, name in (("btc", "Bitcoin Core"), ("bch", "Bitcoin Cash Node")):
        a = [e for e in act if e["node"] == key]
        rules = {}
        for e in a:
            rules[e.get("rule", "?")] = rules.get(e.get("rule", "?"), 0) + 1
        info = nodes_info.get(key, {})
        per_node[key] = {"name": name, "up": info.get("up"), "active_bans": len(a), "by_rule": rules,
                         "concentration": info.get("concentration"), "port": info.get("port"), "good_peers": len(good.get(key, []) or [])}
    recent = sorted(entries, key=lambda e: e.get("banned_at", ""), reverse=True)[:20]
    warns = [dict(v, key=k) for k, v in state.get("conc", {}).items()]
    return {
        "version": 1,
        "generated": iso(t),
        "generated_ts": t,
        "rules": bl.get("rules", {}),
        "limits": {"per_run": MAX_PER_RUN, "per_day": MAX_PER_DAY, "repeat_factor": REPEAT_FACTOR},
        "nodes": per_node,
        "warnings": sorted(warns, key=lambda w: w["key"]),
        "days": days,
        "by_rule_30d": by_rule,
        "bans_30d": len(events),
        "firewall": [x.split() for x in state.get("fw_blocked", [])],
        "firewall_note": state.get("fw_note"),
        "drops_30d": {k: sum(1 for d in state.get("drops", []) if d[1] == k and t - d[0] <= DROPS_KEEP_S)
                      for k in ("btc", "bch")},
        "drops": [{"at": iso(d[0]), "node": d[1], "addr": d[2], "why": d[3], "subver": d[4]}
                  for d in sorted(state.get("drops", []), reverse=True)[:15]],
        "repeat_offenders": [{k: e.get(k) for k in ("ip", "node", "times", "rule", "reason", "subver", "first_seen",
                                                     "banned_at", "banned_until_iso", "lifted")} | {"active": active(e, t)}
                             for e in repeat],
        "worst_networks": [{"net": n["net"], "ips": len(n["ips"]), "bans": n["bans"], "active": n["active"],
                            "rules": n["rules"], "nodes": sorted(n["nodes"]), "whole_banned": sorted(n["whole"]),
                            "hits_since_whole": n.get("since_whole", 0), "firewall": n.get("fw", False)}
                           for n in worst_nets],
        "worst_agents": worst_agents,
        "recent": [{k: e.get(k) for k in ("ip", "node", "times", "rule", "reason", "banned_at", "banned_until_iso",
                                          "lifted", "subver")} | {"active": active(e, t)} for e in recent],
        "good": {k: [{x: g.get(x) for x in ("addr", "score", "hours_connected", "ping_ms", "subver", "last_seen")}
                     for g in (good.get(k) or [])[:8]] for k in ("btc", "bch")},
        "files": {"record": BLACKLIST, "good": GOODPEERS, "report": REPORT},
    }


# ----- firewall blocks for whole-network bans ----------------------------------------

def fw(*args):
    """Run the firewall helper (directly as root, else through sudo); (ok, output)."""
    if not os.path.exists(FW_HELPER):
        return False, "the helper isn't installed"
    cmd = [FW_HELPER, *args] if os.geteuid() == 0 else ["sudo", "-n", FW_HELPER, *args]
    try:
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=90)
    except (OSError, subprocess.SubprocessError) as e:
        return False, str(e)
    return out.returncode == 0, (out.stdout if out.returncode == 0 else (out.stderr or out.stdout)).strip()


def fw_list():
    ok, out = fw("list")
    if not ok:
        return None, out
    have = set()
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[1].isdigit():
            have.add((parts[0], int(parts[1])))
    return have, ""


def fw_wanted(bl, ports, t):
    """(network, port) for each active IPv4 whole-network ban on a node we know the port of."""
    want = {}
    if not bl["rules"].get("subnet_firewall") or not bl["rules"].get("subnet", True):
        return want
    safe = ALWAYS_SAFE + nets(bl.get("never_ban", []))
    for e in bl["entries"]:
        if "/" not in e["ip"] or not active(e, t) or e["node"] not in ports:
            continue
        try:
            n = ipaddress.ip_network(e["ip"], strict=False)
        except ValueError:
            continue
        if (n.version != 4 or not 16 <= n.prefixlen <= 32 or not n.is_global
                or any(n.overlaps(x) for x in safe if x.version == 4)):
            continue
        want[(str(n), ports[e["node"]])] = e
    return want


def fw_sync(bl, state, ports, t, dry):
    """Make the firewall's peer-guard blocks match the active whole-network bans."""
    want = fw_wanted(bl, ports, t)
    have, err = fw_list()
    if have is None:
        if want and state.get("fw_note") != err:
            say(f"FIREWALL not available ({err}); whole-network bans stay in the nodes only")
            if not dry:
                state["fw_note"] = err
        return
    if not dry:
        state.pop("fw_note", None)
    node_of = {v: k for k, v in ports.items()}
    now = set(have)
    for net, port in sorted(set(want) - have):
        e = want[(net, port)]
        if dry:
            say(f"WOULD BLOCK {net} at the firewall on port {port} ({node_of.get(port, '?')})")
            continue
        ok, out = fw("add", net, str(port))
        if ok:
            now.add((net, port))
            say(f"FIREWALL {node_of.get(port, '?')} {net}: blocked on port {port} until {e.get('banned_until_iso')}")
        else:
            failed = state.setdefault("fw_failed", {})
            if failed.get(f"{net} {port}") != out:  # once per error, not every pass
                say(f"ERROR firewall block {net} port {port}: {out}")
                failed[f"{net} {port}"] = out
    for net, port in sorted(have - set(want)):
        if dry:
            say(f"WOULD UNBLOCK {net} at the firewall on port {port}")
            continue
        ok, out = fw("remove", net, str(port))
        if ok:
            now.discard((net, port))
        say(f"FIREWALL {net}: unblocked on port {port} (its ban ended or was lifted)" if ok
            else f"ERROR firewall unblock {net} port {port}: {out}")
    if not dry:
        for key, e in want.items():
            e["firewall"] = key in now
        state["fw_blocked"] = sorted(f"{n} {p}" for n, p in now)


def cmd_firewall(args):
    have, err = fw_list()
    if have is None:
        say(f"firewall helper not available: {err}")
        return 1
    if args.clear:
        for net, port in sorted(have):
            ok, out = fw("remove", net, str(port))
            say(f"unblocked {net} on port {port}" if ok else f"ERROR {net} {port}: {out}")
        bl = load_list()
        bl["rules"]["subnet_firewall"] = False
        save_json(BLACKLIST, bl)
        say("subnet_firewall switched off in blacklist.json (set it to true to block again)")
        return 0
    if not have:
        say("no networks blocked at the firewall")
    for net, port in sorted(have):
        say(f"{net:<20} port {port}")
    return 0


def cmd_run(args):
    bl, state = load_list(), load_json(STATE, {})
    good = load_json(GOODPEERS, {"about": "peer-guard's good peers, best first: dialled after a node starts "
                                          "or when it is short of outgoing peers"})
    seed_events(bl, state)
    p = Pass(bl, state, args.dry_run)
    seen = 0
    live = []
    info = {}
    warns = []
    for node in nodes():
        if node.up():
            live.append(node)
            info[node.key] = {"up": True, "port": node.port}
        else:
            say(f"SKIP {node.key}: {node.name} not answering")
            info[node.key] = {"up": False, "port": node.port}
    p.from_firewall({n.port: n for n in live})
    for node in live:
        seen += 1
        p.reconcile(node)
        p.from_log(node)
        p.from_peers(node)
        try:
            peers = node.rpc("getpeerinfo")
        except RuntimeError:
            continue
        p.connection_spam(node, peers)
        p.subnets(node, peers, good)
        p.stale_outbound(node, peers)
        reconnect(good, state, node, peers, args.dry_run, p.t)
        update_good(good, node, peers, bl, p.t)
        try:
            up = int(node.rpc("uptime"))
        except (RuntimeError, ValueError):
            up = None
        try:
            peers = node.rpc("getpeerinfo")  # after this pass's bans
        except RuntimeError:
            pass
        c = concentration(node, peers, up, p.t)
        warns += c["warnings"]
        info[node.key]["concentration"] = {k: v for k, v in c.items() if k != "warnings"}
    track_warnings(state, warns, p.t, args.dry_run)
    fw_sync(bl, state, {n.key: n.port for n in live}, p.t, args.dry_run)
    state["events"] = [e for e in state.get("events", []) if p.t - e[0] <= EVENTS_KEEP_S]
    state["drops"] = [e for e in state.get("drops", []) if p.t - e[0] <= DROPS_KEEP_S]
    state["nodes_info"] = info
    if not args.dry_run:
        save_json(BLACKLIST, bl)
        save_json(STATE, state)
        save_json(GOODPEERS, good)
        save_json(REPORT, build_report(bl, state, good, info, p.t))
    act = sum(1 for e in bl["entries"] if active(e, p.t))
    cov = f", {p.covered} hit(s) from networks already banned whole" if p.covered else ""
    say(f"done: {p.new_bans} new ban(s), {act} active, {seen} node(s) checked{cov}{' (dry run: nothing changed)' if args.dry_run else ''}")
    return 0 if seen else 1


def cmd_status(args):
    bl, t = load_list(), now_s()
    state = load_json(STATE, {})
    seed_events(bl, state)
    good = load_json(GOODPEERS, {})
    rep = build_report(bl, state, good, state.get("nodes_info", {}), t)
    if getattr(args, "json", False):
        print(json.dumps(rep, indent=2, default=list))
        return 0
    act = [e for e in bl["entries"] if active(e, t)]
    for key, name in (("btc", "Bitcoin Core"), ("bch", "Bitcoin Cash Node")):
        a = [e for e in act if e["node"] == key]
        by = {}
        for e in a:
            by[e.get("rule", "?")] = by.get(e.get("rule", "?"), 0) + 1
        say(f"{name}: {len(a)} active ban(s)" + (f" ({', '.join(f'{k} {v}' for k, v in sorted(by.items()))})" if by else ""))
    recent = sorted(bl["entries"], key=lambda e: e.get("banned_at", ""), reverse=True)[:15]
    if recent:
        say("Most recent:")
        for e in recent:
            state = "lifted" if e.get("lifted") else ("until " + e.get("banned_until_iso", "?")) if active(e, t) else "expired"
            say(f"  {e.get('banned_at', '?')}  {e['node']}  {e['ip']:<40} {e.get('rule', '?'):<12} x{e.get('times', 1)}  {state}  {e.get('reason', '')[:70]}")
    say(f"Bans per day, last {REPORT_DAYS} days ({rep['bans_30d']} in 30 days):")
    for d in rep["days"]:
        if d["total"]:
            parts = [f"{k} {', '.join(f'{r} {n}' for r, n in sorted(d[k].items()))}" for k in ("btc", "bch") if d[k]]
            say(f"  {d['date']}  {d['total']:>3}  {'; '.join(parts)}")
    if not any(d["total"] for d in rep["days"]):
        say("  none")
    if rep["repeat_offenders"]:
        say("Repeat offenders:")  # (drops follow the networks)
        for e in rep["repeat_offenders"]:
            say(f"  {e['ip']:<40} {e['node']}  x{e['times']}  {e.get('rule', '?'):<12} {'active' if e['active'] else 'expired'}  "
                f"{(e.get('subver') or '')[:30]}")
    if rep["worst_networks"] and len(rep["worst_networks"][0]["rules"]) and rep["worst_networks"][0]["ips"] > 1:
        say("Networks banned most (/24, /48):")
        for n in rep["worst_networks"]:
            if n["ips"] < 2:
                break
            whole = (f"  WHOLE NETWORK BANNED ({', '.join(n['whole_banned'])}"
                     f"{', blocked at the firewall' if n.get('firewall') else ''}; came back {n.get('hits_since_whole', 0)} time(s) since)"
                     if n.get("whole_banned") else "")
            say(f"  {n['net']:<22} {n['ips']} address(es), {n['bans']} ban(s), {n['active']} active  "
                f"{', '.join(f'{r} {c}' for r, c in sorted(n['rules'].items()))}{whole}")
    if rep["worst_agents"]:
        say("User agents banned most:")
        for a in rep["worst_agents"][:5]:
            say(f"  {a['ips']:>3}  {a['subver'][:60]}")
    for key, name in (("btc", "Bitcoin Core"), ("bch", "Bitcoin Cash Node")):
        c = (rep["nodes"].get(key) or {}).get("concentration")
        if c:
            say(f"Peers, {name}: {c['out']['n']} outgoing in {c['out']['networks']} network(s), "
                f"{c['in']['n']} incoming in {c['in']['networks']}")
    d30 = rep.get("drops_30d") or {}
    if rep.get("drops"):
        say(f"Stale outgoing peers dropped, not banned (30 days: Core {d30.get('btc', 0)}, BCHN {d30.get('bch', 0)}):")
        for d in rep["drops"][:8]:
            say(f"  {d['at']}  {d['node']}  {d['addr']:<24} {d['why']}  {d['subver'][:30]}")
    if rep["warnings"]:
        say("CONCENTRATION WARNINGS:")
        for w in rep["warnings"]:
            say(f"  {w['node']}: {w['text']} (since {w['since']}, seen in {w['passes']} pass(es)"
                f"{'' if w.get('now', True) else ', not in the last one'})")
    else:
        say("Concentration: no warnings")
    for key, name in (("btc", "Bitcoin Core"), ("bch", "Bitcoin Cash Node")):
        g = good.get(key, [])
        if g:
            say(f"Good peers, {name} ({len(g)}; dialled after a restart):")
            for x in g[:8]:
                say(f"  {x['addr']:<46} score {x.get('score'):>5}  {x.get('hours_connected')} h  ping {x.get('ping_ms')} ms  {x.get('subver', '')[:40]}")
    say(f"Record: {BLACKLIST}, {GOODPEERS}, {REPORT}")
    return 0


def pick_nodes(which):
    want = {"btc": ["btc"], "bch": ["bch"], "both": ["btc", "bch"]}[which]
    return [n for n in nodes() if n.key in want]


def cmd_ban(args):
    ip = ipaddress.ip_address(args.ip)
    bl, state = load_list(), load_json(STATE, {})
    if protected(ip, bl):
        say(f"{ip} is on your network or in never_ban: not banned")
        return 1
    p = Pass(bl, state, False)
    secs = int(args.days * DAY) if args.days else None
    for node in pick_nodes(args.node):
        p.ban(node, ip, "manual", args.reason or "banned by hand", "manual", seconds=secs)
    save_json(BLACKLIST, bl)
    save_json(STATE, state)
    return 0


def cmd_unban(args, quiet=False):
    bl, t = load_list(), now_s()
    for node in pick_nodes(args.node):
        try:
            node.rpc("setban", args.ip, "remove")
            say(f"unbanned {args.ip} on {node.name}")
        except RuntimeError as e:
            if not quiet:
                say(f"{node.name}: {e}")
        e = find_entry(bl, args.ip, node.key)
        if e:
            e.update(lifted=True, lifted_at=iso(t))
    save_json(BLACKLIST, bl)
    if "/" in args.ip and os.path.exists(FW_HELPER):
        state = load_json(STATE, {})
        fw_sync(bl, state, {n.key: n.port for n in nodes()}, t, False)
        save_json(STATE, state)
    return 0


def cmd_allow(args):
    net = ipaddress.ip_network(args.ip, strict=False)
    bl = load_list()
    if str(net) not in bl["never_ban"]:
        bl["never_ban"].append(str(net))
    save_json(BLACKLIST, bl)
    say(f"{net} added to never_ban")
    if net.num_addresses == 1:
        args.ip, args.node = str(net.network_address), "both"
        cmd_unban(args, quiet=True)
    return 0


def cmd_up(args):
    """Exit 0 if the node answers RPC (the installer waits on this after a restart)."""
    return 0 if any(n.key == args.node and n.up() for n in nodes()) else 1


def cmd_import(args):
    """Merge another box's record into this one. Only bans still running come
    over (with their own end time and evidence, marked with where they came
    from); an address already on record here keeps this box's entry. The next
    pass puts them on the nodes (as for a ban the node lost)."""
    try:
        other = json.load(open(args.blacklist))
    except (OSError, ValueError) as e:
        say(f"can't read {args.blacklist}: {e}")
        return 1
    src = os.path.basename(args.blacklist)
    bl, t = load_list(), now_s()
    n_ban = n_net = 0
    for e in other.get("entries", []):
        if not isinstance(e, dict) or not active(e, t) or e.get("node") not in ("btc", "bch"):
            continue
        try:
            ip = ipaddress.ip_address(e["ip"])
        except (KeyError, ValueError):
            continue
        if protected(ip, bl) or find_entry(bl, e["ip"], e["node"]):
            continue
        rec = dict(e)
        rec["evidence"] = f"imported from {src}: " + str(e.get("evidence", ""))[:260]
        rec["imported"] = iso(t)
        bl["entries"].append(rec)
        n_ban += 1
    for n in other.get("never_ban", []):
        if n not in bl["never_ban"]:
            bl["never_ban"].append(n)
    have = {w.get("subnet") for w in bl["watch_subnets"]}
    for w in other.get("watch_subnets", []):
        if isinstance(w, dict) and w.get("subnet") and w["subnet"] not in have:
            bl["watch_subnets"].append(w)
            have.add(w["subnet"])
            n_net += 1
    if n_ban:
        state = load_json(STATE, {})
        seed_events(bl, state)
        have_ev = {(e[1], e[2]) for e in state["events"]}
        for e in bl["entries"]:
            if e.get("imported") == iso(t) and (e["node"], e["ip"]) not in have_ev:
                try:
                    ts = int(dt.datetime.strptime(e["banned_at"], "%Y-%m-%dT%H:%M:%SZ")
                             .replace(tzinfo=dt.timezone.utc).timestamp())
                except (KeyError, ValueError):
                    ts = t
                state["events"].append([ts, e["node"], e["ip"], e.get("rule", "?")])
        state["events"].sort()
        save_json(STATE, state)
    save_json(BLACKLIST, bl)
    say(f"imported {n_ban} active ban(s) and {n_net} watched range(s) from {src}")
    if args.goodpeers:
        try:
            og = json.load(open(args.goodpeers))
        except (OSError, ValueError) as e:
            say(f"can't read {args.goodpeers}: {e}")
            return 1
        good = load_json(GOODPEERS, {"about": "peer-guard's good peers, best first: dialled after a node starts "
                                              "or when it is short of outgoing peers"})
        n_good = 0
        for key in ("btc", "bch"):
            mine = good.setdefault(key, [])
            addrs = {g["addr"] for g in mine}
            for g in og.get(key, []):
                if isinstance(g, dict) and g.get("addr") and g["addr"] not in addrs:
                    # Kept until this box has seen them itself (forgotten after 14 days unseen).
                    mine.append(dict(g, imported=iso(t), last_seen_ts=t))
                    addrs.add(g["addr"])
                    n_good += 1
            mine.sort(key=lambda g: (-g.get("score", 0), g["addr"]))
            good[key] = mine[:GOOD_KEEP]
        save_json(GOODPEERS, good)
        say(f"imported {n_good} good peer(s) from {os.path.basename(args.goodpeers)}")
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0], formatter_class=argparse.RawDescriptionHelpFormatter,
                                 epilog=__doc__.split("\n", 2)[2])
    sp = ap.add_subparsers(dest="cmd", required=True)
    r = sp.add_parser("run")
    r.add_argument("--dry-run", action="store_true")
    fwp = sp.add_parser("firewall")
    fwp.add_argument("--clear", action="store_true")
    st = sp.add_parser("status")
    st.add_argument("--json", action="store_true")
    b = sp.add_parser("ban")
    b.add_argument("ip")
    b.add_argument("--node", choices=["btc", "bch", "both"], default="both")
    b.add_argument("--days", type=float)
    b.add_argument("--reason")
    u = sp.add_parser("unban")
    u.add_argument("ip")
    u.add_argument("--node", choices=["btc", "bch", "both"], default="both")
    a = sp.add_parser("allow")
    a.add_argument("ip")
    up = sp.add_parser("up")
    up.add_argument("node", choices=["btc", "bch"])
    im = sp.add_parser("import")
    im.add_argument("blacklist")
    im.add_argument("goodpeers", nargs="?")
    args = ap.parse_args()
    return {"run": cmd_run, "status": cmd_status, "ban": cmd_ban, "unban": cmd_unban, "allow": cmd_allow,
            "firewall": cmd_firewall, "up": cmd_up, "import": cmd_import}[args.cmd](args)


if __name__ == "__main__":
    sys.exit(main())
