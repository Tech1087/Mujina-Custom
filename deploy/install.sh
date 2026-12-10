#!/usr/bin/env bash
# Install Mujina on this machine, from this clone of the repository.
#
#   git clone https://github.com/Tech1087/Mujina-Custom.git
#   cd Mujina-Custom
#   sudo deploy/install.sh
#
# Options (all optional; without them it asks):
#   --nodes=btc|bch|both|none  install Bitcoin Core / Bitcoin Cash Node if none is found
#   --prune=MB|full            for nodes it installs (default: asks; 10000 when disk is short)
#   --https | --no-https       web page over HTTPS with a self-signed certificate (default: asks, yes)
#   --ui-port=PORT             web page port (default 8088, or the next free one)
#   --test                     run the test suite after building
#   --yes                      take the defaults without asking
#   --allow-other-os           try on something other than Ubuntu 24.04
#
# What it does, and nothing else: apt packages for building; a private Rust
# toolchain in /opt/mujina/rust; builds Mujina from source into
# /opt/mujina/releases (with /opt/mujina/current pointing at the one in use);
# a system user "mujina" (groups dialout and systemd-journal); settings in
# /etc/mujina; records in /var/lib/mujina; a udev rule for the boards' USB;
# the node helper and its one sudoers rule; mujina.service and its watchdog;
# the mujinactl command. It changes no kernel, power, network or CPU setting.
set -Eeuo pipefail
trap 'printf "install.sh: stopped at line %s: %s\n" "$LINENO" "$BASH_COMMAND" >&2' ERR
here=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
case "${1:-}" in -h|--help) sed -n '2,24p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;; esac
[[ $EUID -eq 0 ]] || { echo "Run it with sudo: sudo deploy/install.sh $*" >&2; exit 1; }
exec bash "$here/mujinactl" install "$@"
