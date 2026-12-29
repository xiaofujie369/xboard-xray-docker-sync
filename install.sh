#!/bin/sh
# XBoard + 官方 Xray-core 节点安装脚本（预编译，无需 Docker / Python）
#
#   sh install.sh [install|update|uninstall]
#
# 批量安装可以用环境变量跳过提问：
#   PANEL_URL=https://面板 PANEL_TOKEN=密钥 NODES=1:vless sh install.sh
# XBR_BASE 可指定下载地址（镜像或本地 file:// 目录），文件校验不变。
set -eu

VERSION="2.0.0"
XRAY_VERSION="26.5.9"
SHA_XBR_AMD64="8d62622180d34d5c34cad3bcf178206cb2f4cb0e02a076402f3e74d126839291"
SHA_XBR_ARM64="971eb05cd0eabcc55e1e35b8a29dd74b53edc5acc0fff99dada2d41c365264d9"
SHA_XRAY_AMD64="7a3fdc6c98ec4ba73312036e09dd5ae783f96bfe68e3e7c54c35743fe4945432"
SHA_XRAY_ARM64="d646ea816e52fc09a578054844f0b2de176d0b0cc85d54a846266cb23e282b47"
BASE="${XBR_BASE:-https://github.com/xiaofujie369/xboard-xray-docker-sync/releases/download/v$VERSION}"

BIN=/usr/local/bin/xbr
XRAY_DIR=/opt/xray
SYNC_DIR=/opt/xray-sync
ENV_FILE=$SYNC_DIR/.env
WORK=$XRAY_DIR/.install

say() { echo "==> $*"; }
die() { echo "[ERROR] $*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

[ "$(id -u)" = 0 ] || die "请使用 root 运行"

if [ -d /run/systemd/system ]; then INIT=systemd
elif has rc-service; then INIT=openrc
else INIT=none
fi

case "$(uname -m)" in
  x86_64|amd64) ARCH=amd64; SHA_XBR=$SHA_XBR_AMD64; SHA_XRAY=$SHA_XRAY_AMD64 ;;
  aarch64|arm64) ARCH=arm64; SHA_XBR=$SHA_XBR_ARM64; SHA_XRAY=$SHA_XRAY_ARM64 ;;
  *) ARCH=unknown ;;
esac

fetch() { # 文件名 sha256
  case "$BASE" in
    file://*) cp "${BASE#file://}/$1" "$WORK/$1" ;;
    *) if has curl; then curl -fL --retry 3 --connect-timeout 15 -sS "$BASE/$1" -o "$WORK/$1"
       elif has wget; then wget -q -O "$WORK/$1" "$BASE/$1"
       else die "需要 curl 或 wget"
       fi ;;
  esac || die "下载失败: $BASE/$1"
  echo "$2  $WORK/$1" | sha256sum -c >/dev/null 2>&1 || die "文件校验失败: $1"
}

ask() { # 变量名 提示 [hide]
  eval "v=\${$1:-}"
  if [ -z "$v" ]; then
    [ -r /dev/tty ] && (: </dev/tty) 2>/dev/null || die "请通过环境变量提供 $1"
    printf '%s' "$2" >/dev/tty
    [ -z "${3:-}" ] || stty -echo </dev/tty 2>/dev/null || true
    IFS= read -r v </dev/tty || true
    [ -z "${3:-}" ] || { stty echo </dev/tty 2>/dev/null || true; echo >/dev/tty; }
  fi
  # 去掉粘贴时可能带入的控制字符和空白
  v=$(printf '%s' "$v" | LC_ALL=C tr -cd '\041-\176')
  [ -n "$v" ] || die "$1 不能为空"
  eval "$1=\$v"
}

svc() {
  if [ "$INIT" = systemd ]; then systemctl "$1" xbr; else rc-service xbr "$1"; fi
}

configure() {
  if [ -s "$ENV_FILE" ]; then
    say "沿用现有配置 $ENV_FILE"
    return
  fi
  ask PANEL_URL "XBoard 面板地址，例如 https://bs.example.com: "
  ask PANEL_TOKEN "XBoard 通讯密钥（输入时不显示）: " hide
  ask NODES "节点列表，例如 3047:vless,8881:shadowsocks: "
  mkdir -p "$SYNC_DIR"
  (umask 077; cat >"$ENV_FILE" <<EOF
PANEL_URL=$PANEL_URL
PANEL_TOKEN=$PANEL_TOKEN
NODES=$NODES
SYNC_INTERVAL=60
REPORT_INTERVAL=60
EOF
  )
  NEW_ENV=1
}

put_files() {
  say "下载 xbr $VERSION ($ARCH)"
  rm -rf "$WORK"; mkdir -p "$WORK" "$XRAY_DIR/bin" "$XRAY_DIR/config" "$XRAY_DIR/logs"
  trap 'rm -rf "$WORK"' EXIT
  fetch "xbr-linux-$ARCH.tar.gz" "$SHA_XBR"
  tar -xzf "$WORK/xbr-linux-$ARCH.tar.gz" -C "$WORK"
  if [ "$(cat "$XRAY_DIR/bin/.version" 2>/dev/null)" != "$XRAY_VERSION" ] || [ ! -x "$XRAY_DIR/bin/xray" ]; then
    say "下载官方 Xray-core $XRAY_VERSION"
    fetch "xray-$XRAY_VERSION-linux-$ARCH.tar.gz" "$SHA_XRAY"
    mkdir "$WORK/xray"
    tar -xzf "$WORK/xray-$XRAY_VERSION-linux-$ARCH.tar.gz" -C "$WORK/xray"
    NEW_XRAY=1
  fi
  "$WORK/xbr" version >/dev/null || die "程序无法在本机运行"
}

place_files() {
  if [ -n "${NEW_XRAY:-}" ]; then
    # 先改名再覆盖，正在运行的程序不受影响
    for f in xray geoip.dat geosite.dat LICENSE; do mv -f "$WORK/xray/$f" "$XRAY_DIR/bin/$f"; done
    chown -R 0:0 "$XRAY_DIR/bin"
    chmod 755 "$XRAY_DIR" "$XRAY_DIR/bin" "$XRAY_DIR/bin/xray"
    chmod 644 "$XRAY_DIR"/bin/*.dat
    echo "$XRAY_VERSION" >"$XRAY_DIR/bin/.version"
  fi
  mkdir -p "${BIN%/*}"
  [ ! -f "$BIN" ] || cp -p "$BIN" "$WORK/xbr.old"
  cp "$WORK/xbr" "$BIN.new"; chmod 755 "$BIN.new"; mv -f "$BIN.new" "$BIN"
  ln -sf xbr "${BIN%/*}/xray-sync"
}

put_service() {
  if [ "$INIT" = systemd ]; then
    cat >/etc/systemd/system/xbr.service <<EOF
[Unit]
Description=XBoard node agent (Xray-core)
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=$BIN run
ExecReload=/bin/kill -HUP \$MAINPID
Restart=always
RestartSec=5
# 停止时先由 xbr 上报最后的流量，再关闭 Xray
KillMode=mixed
TimeoutStopSec=25
OOMPolicy=continue

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable xbr >/dev/null 2>&1
  else
    cat >/etc/init.d/xbr <<EOF
#!/sbin/openrc-run
name="xbr"
description="XBoard node agent (Xray-core)"
supervisor="supervise-daemon"
command="$BIN"
command_args="run"
respawn_delay=5
respawn_max=0
retry="TERM/25/KILL/5"
output_log="$XRAY_DIR/logs/xbr.log"
error_log="$XRAY_DIR/logs/xbr.log"
depend() {
  need net
  after firewall
}
EOF
    chmod 755 /etc/init.d/xbr
    rc-update add xbr default >/dev/null 2>&1
  fi
}

old_running() { [ -f /etc/systemd/system/xboard-sync.service ] || [ -f /etc/systemd/system/xboard-report.service ]; }
old_container() { has docker && docker inspect xray-core >/dev/null 2>&1; }

stop_old() {
  if old_running; then
    MIGRATE=1
    say "停止旧版（Python + Docker）"
    systemctl stop xboard-sync xboard-report 2>/dev/null || true
    # 旧版停止前最后上报一次流量
    timeout 40 python3 "$SYNC_DIR/xboard_report.py" >/dev/null 2>&1 || true
  fi
  if old_container; then
    MIGRATE=1
    docker update --restart=no xray-core >/dev/null
    docker stop xray-core >/dev/null
  fi
}

restore_old() {
  say "新版未能启动，恢复旧版"
  svc stop >/dev/null 2>&1 || true
  if [ "$INIT" = systemd ]; then systemctl disable xbr >/dev/null 2>&1 || true; fi
  [ ! -f "$WORK/config.old" ] || cp "$WORK/config.old" "$XRAY_DIR/config/config.json"
  if old_container; then
    chmod 755 "$XRAY_DIR/config"; chmod 644 "$XRAY_DIR/config/config.json"
    chmod 777 "$XRAY_DIR/logs"; chmod 666 "$XRAY_DIR"/logs/*.log 2>/dev/null || true
    docker update --restart=always xray-core >/dev/null; docker start xray-core >/dev/null || true
  fi
  if old_running; then systemctl start xboard-sync xboard-report || true; fi
}

healthy() {
  i=0
  while [ $i -lt 45 ]; do
    if out=$("$BIN" status 2>/dev/null) && ! echo "$out" | grep -q WARN && echo "$out" | grep -q "节点 "; then
      return 0
    fi
    sleep 1; i=$((i + 1))
  done
  return 1
}

install() {
  [ "$ARCH" != unknown ] || die "不支持的 CPU: $(uname -m)（支持 x86_64 和 arm64）"
  [ "$INIT" != none ] || die "需要 systemd 或 OpenRC"
  NEW_ENV=""; MIGRATE=""
  configure
  put_files
  say "检查面板和节点"
  if ! "$WORK/xbr" check; then
    [ -z "$NEW_ENV" ] || rm -f "$ENV_FILE"
    die "检查未通过，没有改动正在运行的服务"
  fi
  [ ! -f "$XRAY_DIR/config/config.json" ] || cp -p "$XRAY_DIR/config/config.json" "$WORK/config.old"
  place_files
  stop_old
  put_service
  say "启动服务"
  svc restart >/dev/null 2>&1 || true
  if ! healthy; then
    "$BIN" status || true
    "$BIN" logs 2>/dev/null | tail -n 15 || true
    if [ -n "$MIGRATE" ]; then
      restore_old
    elif [ -f "$WORK/xbr.old" ]; then
      say "恢复上一个版本"
      cp "$WORK/xbr.old" "$BIN.new"; mv -f "$BIN.new" "$BIN"
      svc restart >/dev/null 2>&1 || true
    fi
    die "安装未成功，请根据上面的信息排查"
  fi
  if [ -n "$MIGRATE" ]; then
    systemctl disable xboard-sync xboard-report >/dev/null 2>&1 || true
    mkdir -p "$SYNC_DIR/legacy"
    mv -f /etc/systemd/system/xboard-sync.service /etc/systemd/system/xboard-report.service \
      "$SYNC_DIR"/xboard_*.py "$SYNC_DIR/manage.sh" "$SYNC_DIR/healthcheck.sh" "$SYNC_DIR/legacy/" 2>/dev/null || true
    systemctl daemon-reload
  fi
  echo
  "$BIN" status
  echo
  echo "安装完成。管理菜单: xbr"
  if [ -n "$MIGRATE" ] && has docker; then
    echo "旧的 xray-core 容器已停止但没有删除。确认新版正常、且没有其他容器后，可以卸载 Docker 释放约 120MB 内存。"
  fi
}

uninstall() {
  if [ "${YES:-}" != 1 ]; then
    printf '确认卸载 xbr 和 Xray? [y/N]: ' >/dev/tty
    read -r a </dev/tty
    case "$a" in y|Y) ;; *) echo "已取消"; exit 0 ;; esac
  fi
  svc stop >/dev/null 2>&1 || true
  if [ "$INIT" = systemd ]; then
    systemctl disable xbr >/dev/null 2>&1 || true
    rm -f /etc/systemd/system/xbr.service; systemctl daemon-reload
  else
    rc-update del xbr default >/dev/null 2>&1 || true
    rm -f /etc/init.d/xbr
  fi
  rm -f "$BIN" "${BIN%/*}/xray-sync"
  rm -rf "$XRAY_DIR/bin"
  echo "已卸载。配置保留在 $XRAY_DIR 和 $SYNC_DIR，不需要可手动删除。"
}

case "${1:-install}" in
  install|update) install ;;
  uninstall) uninstall ;;
  *) die "用法: sh install.sh [install|update|uninstall]" ;;
esac
