//! 统一性能日志：一个阶段一行，超过预算标 `SLOW`
//!
//! 固定格式，便于 `grep [PERF]` 与跨版本对比：
//!
//! ```text
//! [PERF] first-frame 312 ms SLOW (budget 300) · rss 62 MB
//! [PERF] decode 411 ms · a.jpg 8000x3000 1/8 wic texture 1000x375 2.20 MB · preloaded
//! [PERF] cache-hit · a.jpg 4000x3000 → 2000px
//! ```
//!
//! 预算取自 `AGENTS.md` 的方向性指标，只用于标注，不改变行为。

use std::fmt::Arguments;
use std::time::Duration;

/// 进程启动到首帧
pub const FIRST_FRAME_MS: u128 = 300;
/// 启动到首图纹理上屏
pub const FIRST_IMAGE_MS: u128 = 500;
/// 一批缩略图（视口附近）
pub const THUMB_BATCH_MS: u128 = 120;
/// 一次目录重扫
pub const DIR_SCAN_MS: u128 = 50;
/// 一张预取图；正常 30–40 ms，只记录超时的
pub const PREFETCH_MS: u128 = 120;
/// 一次连续翻页低清预览（probe + 内嵌缩略图 / WIC 1/8 兜底）；只记录超时的
pub const PREVIEW_MS: u128 = 60;

/// 耗时是否超过预算（`log` 标 `SLOW` 的判定，调用方也可用来跳过常规样本）
pub fn over_budget(elapsed: Duration, budget_ms: u128) -> bool {
    elapsed.as_millis() > budget_ms
}

/// 记录一个带耗时的阶段；`budget` 为 `None` 时只记录不判定
pub fn log(stage: &str, elapsed: Duration, budget: Option<u128>, detail: Arguments<'_>) {
    crate::log::write(&line(stage, elapsed, budget, detail));
}

/// 记录一个瞬时事件（缓存命中、换档等），没有可比的耗时
pub fn event(stage: &str, detail: Arguments<'_>) {
    crate::log::write(&event_line(stage, detail));
}

fn line(stage: &str, elapsed: Duration, budget: Option<u128>, detail: Arguments<'_>) -> String {
    let millis = elapsed.as_millis();
    let mut line = format!("[PERF] {stage} {millis} ms");
    if budget.is_some_and(|limit| over_budget(elapsed, limit)) {
        line.push_str(" SLOW");
    }
    if let Some(limit) = budget {
        line.push_str(&format!(" (budget {limit})"));
    }
    push_detail(&mut line, detail);
    line
}

fn event_line(stage: &str, detail: Arguments<'_>) -> String {
    let mut line = format!("[PERF] {stage}");
    push_detail(&mut line, detail);
    line
}

fn push_detail(line: &mut String, detail: Arguments<'_>) {
    let detail = detail.to_string();
    if !detail.is_empty() {
        line.push_str(" · ");
        line.push_str(&detail);
    }
}

/// 记录带耗时的阶段，参数同 `log`
#[macro_export]
macro_rules! perf_log {
    ($stage:expr, $elapsed:expr, $budget:expr, $($arg:tt)*) => {{
        $crate::perf::log($stage, $elapsed, $budget, format_args!($($arg)*));
    }};
}

/// 记录瞬时事件，参数同 `event`
#[macro_export]
macro_rules! perf_event {
    ($stage:expr, $($arg:tt)*) => {{
        $crate::perf::event($stage, format_args!($($arg)*));
    }};
}

#[cfg(test)]
mod tests {
    use super::{event_line, line, over_budget};
    use std::time::Duration;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn marks_slow_only_over_budget() {
        assert_eq!(
            line("first-frame", ms(299), Some(300), format_args!("rss 62 MB")),
            "[PERF] first-frame 299 ms (budget 300) · rss 62 MB"
        );
        assert_eq!(
            line("first-frame", ms(301), Some(300), format_args!("")),
            "[PERF] first-frame 301 ms SLOW (budget 300)"
        );
    }

    #[test]
    fn omits_budget_and_detail_when_absent() {
        assert_eq!(
            line("prefetch", ms(88), None, format_args!("")),
            "[PERF] prefetch 88 ms"
        );
    }

    #[test]
    fn over_budget_matches_slow_flag() {
        assert!(!over_budget(ms(120), 120));
        assert!(over_budget(ms(121), 120));
    }

    #[test]
    fn event_line_has_no_timing() {
        assert_eq!(
            event_line("memory", format_args!("after 16 images · RSS 80/80 MB")),
            "[PERF] memory · after 16 images · RSS 80/80 MB"
        );
    }
}
