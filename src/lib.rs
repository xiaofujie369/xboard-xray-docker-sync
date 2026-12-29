pub mod cert;
pub mod compile;
pub mod core;
pub mod daemon;
pub mod env;
pub mod grpc;
pub mod menu;
pub mod panel;
pub mod report;
pub mod sys;
pub mod val;

pub type Result<T> = std::result::Result<T, String>;

/// Timestamps come from journald / supervise-daemon, so lines stay short.
#[macro_export]
macro_rules! log {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}
