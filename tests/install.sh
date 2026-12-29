#!/bin/sh
# Installer test on Alpine with OpenRC:  tests/install.sh <image for the fake panel> <xray dir>
set -eu
image=$1 xray=$(realpath "$2") id=xbr-inst-$$ d=$(mktemp -d); cd "$(dirname "$0")/.."
trap 'docker rm -f $id-t $id-n >/dev/null 2>&1; rm -rf "$d"' EXIT
docker run -d --name $id-t --cap-add NET_ADMIN -v "$PWD/tests:/t:ro" -v "$xray:/x:ro" -v "$d:/s" "$image" python3 -u /t/load.py /x/xray /s >/dev/null
while [ ! -e "$d/ready" ]; do sleep 0.2; done
docker run -d --init --name $id-n --network container:$id-t --memory 128m -v "$PWD:/w:ro" alpine:3 sh -c 'apk add -q openrc && mkdir -p /run/openrc && touch /run/openrc/softlevel && touch /ready && sleep 600' >/dev/null
run() { docker exec -e XBR_BASE=file:///w/dist -e YES=1 "$@"; }
until docker exec $id-n test -e /ready; do sleep 0.3; done
step() { echo; echo "## $*"; }
env="-e PANEL_URL=http://127.0.0.1:8000 -e NODES=1:vless"
step "no settings and no terminal"; run $id-n sh /w/install.sh </dev/null && exit 1
step "wrong protocol leaves nothing behind"
run -e PANEL_URL=http://127.0.0.1:8000 -e NODES=1:trojan -e PANEL_TOKEN=t $id-n sh /w/install.sh && exit 1
docker exec $id-n sh -c '! ls /opt/xray-sync/.env /usr/local/bin/xbr /etc/init.d/xbr 2>/dev/null'
step "tampered download"
docker exec $id-n sh -c 'mkdir /bad && cp /w/dist/* /bad && echo x >>/bad/xbr-linux-amd64.tar.gz'
run $env -e PANEL_TOKEN=t -e XBR_BASE=file:///bad $id-n sh /w/install.sh && exit 1
docker exec $id-n rm -rf /opt/xray-sync/.env /bad
step "install"; run $env -e PANEL_TOKEN=t $id-n sh /w/install.sh
docker exec $id-n sh -c 'rc-service xbr status; rc-update show | grep xbr; ls -l /opt/xray-sync/.env /opt/xray/config/config.json; du -sm /opt/xray /usr/local/bin/xbr; cat /opt/xray/logs/xbr.log; ls -a /opt/xray'
step "update"; run $id-n sh /w/install.sh update | tail -5
step "menu"; printf '7\n\n10\n\n11\n\n13\n\nq\n' | docker exec -i $id-n xbr | grep -v '^[0-9]*\. \|^$' | tail -40
step "sync"; docker exec $id-n xbr sync | tail -2
step "uninstall"; run $id-n sh /w/install.sh uninstall
docker exec $id-n sh -c '! ls /usr/local/bin/xbr /etc/init.d/xbr /opt/xray/bin 2>/dev/null; ! pgrep xray; ls /opt/xray-sync/.env'
echo; echo "installer ok"
