#!/bin/sh
# 兼容旧版菜单，实际逻辑在 install.sh
set -eu
url=https://raw.githubusercontent.com/xiaofujie369/xboard-xray-docker-sync/main/install.sh
f=$(mktemp)
trap 'rm -f "$f"' EXIT
if command -v curl >/dev/null 2>&1; then curl -fsSL "$url" -o "$f"; else wget -qO "$f" "$url"; fi
sh "$f" uninstall
