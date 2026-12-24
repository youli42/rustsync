//! 诊断时设置 RUSTSYNC_MEASURE。只记录阶段名、微秒和字节数，不记录路径或设备标识。
use std::{sync::OnceLock, time::Instant};
pub(crate) struct Span(&'static str, Option<Instant>, u64);
pub(crate) fn start(stage: &'static str) -> Span {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    Span(
        stage,
        ENABLED
            .get_or_init(|| std::env::var_os("RUSTSYNC_MEASURE").is_some())
            .then(Instant::now),
        0,
    )
}
impl Span {
    pub fn bytes(mut self, n: u64) -> Self {
        self.2 = n;
        self
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        if let Some(t) = self.1 {
            eprintln!("RS_PHASE {} {} {}", self.0, t.elapsed().as_micros(), self.2);
        }
    }
}
