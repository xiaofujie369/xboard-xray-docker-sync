use xbr::{daemon, menu};

const HELP: &str = "\
xbr — XBoard 节点管理（官方 Xray-core）

  xbr            打开管理菜单
  xbr status     查看运行状态
  xbr sync       立即同步面板配置
  xbr check      只检查面板连接和节点配置，不改动任何东西
  xbr logs       查看日志
  xbr run        前台运行服务（由 systemd / OpenRC 调用）
  xbr version    显示版本";

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    let result = match arg.as_str() {
        "" => menu::main(),
        "run" => daemon::run(),
        "check" => daemon::check(),
        "status" => menu::status(),
        "sync" => menu::sync_now(),
        "logs" => menu::service_logs(),
        "version" | "-V" | "--version" => {
            println!("xbr {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "help" | "-h" | "--help" => {
            println!("{HELP}");
            Ok(())
        }
        other => Err(format!("未知命令: {other}\n\n{HELP}")),
    };
    if let Err(e) = result {
        eprintln!("[ERROR] {e}");
        std::process::exit(1);
    }
}
