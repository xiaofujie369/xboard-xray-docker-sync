# XBoard Xray 节点（xbr）

把 [XBoard](https://github.com/cedar2025/Xboard) 面板的节点配置同步到官方 Xray-core，并上报流量、在线用户和机器状态。

2.0 用 Rust 重写，面向小内存 NAT VPS：一个约 2.5MB 的静态程序直接管理 Xray，不再需要 Docker、Python 或任何运行库。安装的都是编译好的文件，不在 VPS 上编译。

## 配置要求

| | |
|---|---|
| 内存 | 128MB 可用（xbr 约 3–5MB，Xray 约 35–45MB） |
| 硬盘 | 约 70MB，安装过程中约需 150MB |
| 系统 | systemd（Debian / Ubuntu / CentOS 等）或 OpenRC（Alpine） |
| CPU | x86_64、arm64 |

## 安装

```sh
curl -fsSL https://raw.githubusercontent.com/xiaofujie369/xboard-xray-docker-sync/main/install.sh -o install.sh
sh install.sh
```

没有 curl 时用 `wget -O install.sh 地址`。

批量下发时用环境变量提供参数，不会提问：

```sh
PANEL_URL=https://面板地址 PANEL_TOKEN=通讯密钥 NODES=3047:vless,8881:shadowsocks sh install.sh
```

安装脚本先检查面板和节点，不通过就退出，不改动正在运行的服务。下载的文件按 `install.sh` 里写死的 SHA-256 校验。

GitHub Release 不支持 IPv6。纯 IPv6 机器请把 `dist` 里的文件放到自己的地址，再加上 `XBR_BASE=https://你的地址`。

### 从旧版（Python + Docker）升级

直接运行同一个安装脚本，或在旧菜单里选“更新脚本”。原来的 `/opt/xray-sync/.env` 会沿用。旧服务在新版检查通过后才停止；新版启动失败会自动恢复旧版。

旧的 `xray-core` 容器只停止、不删除。确认正常且没有其他容器后，卸载 Docker 可以再省约 120MB 内存。

旧版代码保留在标签 [`v1-python`](https://github.com/xiaofujie369/xboard-xray-docker-sync/tree/v1-python)。

## 使用

```
xbr            管理菜单
xbr status     运行状态
xbr sync       立即同步面板配置
xbr check      只检查面板连接和节点配置，不改动任何东西
xbr logs       查看日志
```

NAT 机器上，面板里节点的“服务端口”填内部端口，“连接端口”填商家映射出来的外部端口。

## 支持的协议

VLESS（Reality、TLS、Vision）、VMess、Trojan、Shadowsocks（含 2022）。传输层支持 TCP、WebSocket、gRPC、HTTPUpgrade、XHTTP、mKCP。

AnyTLS、Hysteria2、TUIC 不在支持范围内。

`NODES` 格式为 `节点ID:协议`，多个用逗号分隔，例如 `3047:vless,8881:shadowsocks,8882:trojan`。

节点自定义出站和路由见 [docs/custom-outbounds.md](docs/custom-outbounds.md)。

## 与旧版的区别

- **用户增减不再重启 Xray**，其他用户的连接不受影响。只有端口、协议、证书路径、路由等变化才重启。旧版每次用户变化都会重启，Reality 节点重启后约有 5 秒无法连接。
- 被移除的用户不能再建立新连接，已经建立的连接会保留到断开为止。
- 面板数据没有变化时只交换一次 304 响应，不重复下载用户列表。
- 面板暂时不可用时，未上报的流量存在本地，恢复后补报，重启也不会丢。如果请求已发出但没有收到结果，这部分流量不再重发，避免重复计费。
- 停止或重启前会先上报最后一段流量。
- 面板下发了 Xray 无法运行的配置时，继续使用旧配置。
- 访问记录通过内存管道交给 xbr 统计在线用户，默认不写硬盘。日志超过 5MB 自动清空。
- Xray 以普通用户身份运行，只保留绑定低端口的权限。

## 可选设置

写在 `/opt/xray-sync/.env`，修改后运行 `xbr` 选“重启服务”。

| 设置 | 默认 | 说明 |
|---|---|---|
| `SYNC_INTERVAL` | 60 | 同步间隔（秒） |
| `REPORT_INTERVAL` | 60 | 上报间隔（秒） |
| `REPORT_ONLINE_TTL` | 180 | 用户无活动多少秒后算离线 |
| `XRAY_MEMORY_LIMIT_MB` | 自动 | Xray 内存软上限；内存 ≤600MB 的机器自动设为一半 |
| `XRAY_GOGC` | 自动 | Go 垃圾回收频率，越小越省内存、越耗 CPU |
| `XRAY_BUFFER_KB` | 自动 | 每条连接的缓冲 |
| `XRAY_ACCESS_LOG_ENABLED` | false | 把访问记录保存到 `/opt/xray/logs/access.log` |
| `XRAY_LOG_MAX_MB` | 5 | 单个日志上限 |
| `XRAY_PRESTART_TEST` | true | 换配置前先检测（空闲内存不足 90MB 时跳过） |
| `XRAY_ENABLE_PANEL_ROUTES` | true | 使用面板路由组 |
| `XRAY_ENABLE_PANEL_DNS_ROUTES` | true | 使用面板路由组里的 DNS |
| `XRAY_ENABLE_PANEL_DEFAULT_DNS` | false | 允许面板把 DNS 规则设为全局默认 |

## 文件位置

```
/usr/local/bin/xbr             主程序
/opt/xray-sync/.env            面板配置
/opt/xray/bin/                 官方 Xray-core 26.5.9 和规则文件
/opt/xray/config/config.json   生成的配置（不要手动修改）
/opt/xray/logs/                日志
```

## 开发

```sh
cargo test
cargo build --release --example compile && python3 tests/differential.py target/release/examples/compile
```

- `tests/differential.py`：用随机面板数据和旧版 Python 逐字节对比生成的配置
- `tests/integration.py`：模拟面板 + 真实 Xray 服务端和客户端，需在容器里以 root 运行
- `tests/load.sh`、`tests/install.sh`：128MB 容器压测、Alpine 安装测试
- `scripts/package.sh`：打包并把校验值写进 `install.sh`

## 许可

本项目为 MIT。发布包内含未修改的官方 [Xray-core](https://github.com/XTLS/Xray-core/tree/v26.5.9)，使用 MPL-2.0 许可。
