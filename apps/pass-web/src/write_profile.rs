//! 仅在显式启用时记录各阶段用时。日志不含账号、文件路径或命令参数。
use std::time::Instant;

#[derive(Default)]
pub(super) struct WriteProfile {
    last: Option<Instant>,
    stages: String,
}

impl WriteProfile {
    pub fn start() -> Self {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled =
            *ENABLED.get_or_init(|| std::env::var("PASS_WEB_PROFILE_WRITES").as_deref() == Ok("1"));
        Self {
            last: enabled.then(Instant::now),
            stages: String::new(),
        }
    }

    pub fn mark(&mut self, name: &'static str) {
        if let Some(last) = &mut self.last {
            use std::fmt::Write;
            let us = last.elapsed().as_micros();
            let _ = write!(self.stages, " {name}_us={us}");
            *last = Instant::now();
        }
    }

    pub fn log(self, part: &'static str) {
        if self.last.is_some() {
            eprintln!(
                "[Pass v{}] write_profile {part}{}",
                env!("CARGO_PKG_VERSION"),
                self.stages
            );
        }
    }
}
