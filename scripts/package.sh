#!/bin/sh
# 打包发布文件并把校验值写进 install.sh
#   scripts/package.sh <amd64 xbr> <arm64 xbr> <Xray-linux-64.zip> <Xray-linux-arm64-v8a.zip>
# Xray 压缩包来自 XTLS/Xray-core 官方 release，内容不做修改。
set -eu
cd "$(dirname "$0")/.."
XRAY_VERSION=$(sed -n 's/^XRAY_VERSION="\(.*\)"/\1/p' install.sh)
OFFICIAL_AMD64=f56c106b7c0159ad386bccd340faa5bbf55fd5c15821ec9e63e6a6ba11d3d1c7
OFFICIAL_ARM64=7bc1da606e26e4ac2d7831181745bb3bcf4dca0fd7825f41388ae032e1247d15
printf '%s  %s\n' "$OFFICIAL_AMD64" "$3" "$OFFICIAL_ARM64" "$4" | sha256sum -c

rm -rf dist; mkdir dist
pack() { tar --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 -C "$1" -cf - . | gzip -9n >"dist/$2"; }
put() { sed -i "s/^$1=.*/$1=\"$(sha256sum "dist/$2" | cut -d' ' -f1)\"/" install.sh; }
one() { # 架构 大写 xbr zip
  t=$(mktemp -d); mkdir "$t/a" "$t/x"; chmod 755 "$t/a" "$t/x"
  install -m755 "$3" "$t/a/xbr"
  pack "$t/a" "xbr-linux-$1.tar.gz"; put "SHA_XBR_$2" "xbr-linux-$1.tar.gz"
  unzip -q "$4" xray geoip.dat geosite.dat LICENSE -d "$t/x"; chmod 755 "$t/x/xray"
  pack "$t/x" "xray-$XRAY_VERSION-linux-$1.tar.gz"; put "SHA_XRAY_$2" "xray-$XRAY_VERSION-linux-$1.tar.gz"
  rm -rf "$t"
}
one amd64 AMD64 "$1" "$3"
one arm64 ARM64 "$2" "$4"
(cd dist && sha256sum -- *.tar.gz >SHA256SUMS)
ls -l dist
