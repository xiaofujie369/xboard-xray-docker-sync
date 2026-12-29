#!/bin/sh
# Run a node inside a 128 MB container and load it from another one.
#   tests/load.sh <image> <xbr> <xray dir> [extra .env lines]
set -eu
image=$1 xbr=$(realpath "$2") xray=$(realpath "$3") id=xbr-load-$$ d=$(mktemp -d)
src=$(realpath "$(dirname "$0")")
trap 'docker rm -f $id-t $id-n >/dev/null 2>&1; rm -rf "$d"' EXIT
printf 'PANEL_URL=http://127.0.0.1:8000\nPANEL_TOKEN=t\nNODES=1:vless\nXRAY_BIN=/x/xray\nREPORT_INTERVAL=5\n%b\n' "${4:-}" >"$d/.env"
docker run -d --name $id-t --cap-add NET_ADMIN --cpus 4 -v "$src:/t:ro" -v "$xray:/x:ro" -v "$d:/s" "$image" python3 -u /t/load.py /x/xray /s >/dev/null
while [ ! -e "$d/ready" ]; do sleep 0.2; done
docker run -d --name $id-n --network container:$id-t --memory 128m --memory-swap 128m --cpus 1 \
  -v "$xbr:/xbr:ro" -v "$xray:/x:ro" -v "$d:/s" -e XBR_ENV=/s/.env "$image" /xbr run >/dev/null
sleep 6
echo "idle:"; docker exec $id-n sh -c 'grep -H VmRSS /proc/[0-9]*/status | head -3'
docker wait $id-t >/dev/null; docker logs $id-t
echo "after load:"; docker exec $id-n sh -c '/xbr status; cd /sys/fs/cgroup; echo "peak $(( $(cat memory/memory.max_usage_in_bytes memory.peak 2>/dev/null | head -1) >> 20 )) MB"; cat memory/memory.oom_control 2>/dev/null | tail -1' || true
docker logs $id-n | tail -8
