//! 托盘上的「正在生成」标识。
//!
//! 关窗只是 hide 到托盘（见 `lib.rs` 的 `on_window_event`），生成会继续跑。
//! 这里只负责把「还在跑」这件事显示出来：生成时给托盘图标叠一个橙点、把
//! tooltip 改成「正在生成…」；并行时多轮一起跑，tooltip 顺带报出轮数，
//! 结束后还原。
//!
//! ## 为什么是计数器而不是 bool
//!
//! 并行会话下同一时刻可能有好几轮在跑，而且一轮结束/另一轮开始时命令退栈
//! 有时间差。用 bool 的话，先结束的那一轮会把标识提前清掉——别的会话明明还在
//! 跑，托盘却显示空闲。计数到 0 才算真的没有生成。
//!
//! ## 失败不影响生成
//!
//! 托盘不一定存在（测试环境），`set_icon` / `set_tooltip` 也可能被系统拒绝。
//! 这些结果只是「看不见」，不该让一轮生成因此失败，所以全部忽略错误。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tauri::image::Image;
use tauri::AppHandle;

const TRAY_ID: &str = "main";
const IDLE_TOOLTIP: &str = "Kivai（开元）";

/// 当前正在生成的轮数。并行会话下可能同时有好几轮。
static GENERATING: Counter = Counter::new();

/// 托盘刷新锁。值记得是**上次画上去的图标状态**（`None` = 还没画过）。
///
/// 并行时一轮结束、另一轮开始可能真在同一时刻发生：两边各自读到旧数字再
/// 去 `set_tooltip`，晚到的那次会把新状态盖回去（全部跑完了 tooltip 还写着
/// 「正在生成…」）。持有这把锁时重新读当前轮数再画，最后进门的那次一定看到
/// 最新值。托盘调用很快，持锁时间可以忽略。
static TRAY_SYNC: Mutex<Option<bool>> = Mutex::new(None);

/// 生成期间的 RAII 标记：构造时 +1，Drop 时 -1。
///
/// 命令层把它绑到 `_generating` 上就行；完成、provider 报错、用户取消、数据库
/// 错误都会走到 Drop，不需要在每个 `?` 前面手动还原。
pub struct GeneratingGuard {
    app: AppHandle,
}

impl GeneratingGuard {
    pub fn new(app: AppHandle) -> Self {
        GENERATING.begin();
        sync_tray(&app);
        Self { app }
    }
}

impl Drop for GeneratingGuard {
    fn drop(&mut self) {
        GENERATING.end();
        sync_tray(&self.app);
    }
}

/// 按**当前**轮数刷新托盘。
///
/// 不拿 `begin`/`end` 返回的那个数字：并发时它可能已经被别的线程改掉了，
/// 用它画图会把更晚的状态盖回去。图标只在 0↔非 0 的边界重画（每次都要改像素），
/// tooltip 每次都更新，并行时能一眼看出还剩几条在跑。
fn sync_tray(app: &AppHandle) {
    let mut icon_busy = TRAY_SYNC.lock().unwrap_or_else(|e| e.into_inner());
    let count = GENERATING.current();
    let busy = count > 0;
    if *icon_busy != Some(busy) {
        apply_icon(app, busy);
        *icon_busy = Some(busy);
    }
    apply_tooltip(app, count);
}

/// 正在生成的轮数计数器。每次增减都报出**新的总数**。
///
/// 抽成独立类型是为了单测能用局部实例，不碰托盘和进程级状态。
struct Counter(AtomicUsize);

impl Counter {
    const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// 当前轮数。托盘刷新以它为准，不拿 `begin`/`end` 当时的返回值。
    fn current(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    /// +1，返回新的轮数。
    fn begin(&self) -> usize {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// -1，返回新的轮数。已经是 0 时不做任何事，防止下溢。
    fn end(&self) -> usize {
        let mut current = self.0.load(Ordering::SeqCst);
        loop {
            if current == 0 {
                return 0;
            }
            match self
                .0
                .compare_exchange_weak(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return current - 1,
                Err(actual) => current = actual,
            }
        }
    }
}

/// 还原/叠上托盘图标。只在轮数 0↔1 的边界调用。
fn apply_icon(app: &AppHandle, generating: bool) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let icon = if generating {
        busy_icon(app)
    } else {
        app.default_window_icon().cloned()
    };
    if let Some(icon) = icon {
        let _ = tray.set_icon(Some(icon));
    }
}

/// 轮数变了就更新 tooltip。`count == 0` 还原成空闲文案。
///
/// 只有一轮时不多写「1」——那是最常见的情形，文案和以前一样。
fn apply_tooltip(app: &AppHandle, count: usize) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let text = match count {
        0 => IDLE_TOOLTIP.to_string(),
        1 => "Kivai（开元）— 正在生成…".to_string(),
        n => format!("Kivai（开元）— 正在生成（{n}）"),
    };
    let _ = tray.set_tooltip(Some(text));
}

/// 在默认图标右下角叠一个橙点，不新增图标资源。
///
/// 点的大小按图标宽度算，并夹在 3–8 像素之间：托盘实际显示可能是 16px，也可能
/// 按 DPI 放大；固定像素会在某一档上消失或糊成一片。
fn busy_icon(app: &AppHandle) -> Option<Image<'static>> {
    let base = app.default_window_icon()?;
    let (width, height) = (base.width(), base.height());
    if width == 0 || height == 0 {
        return None;
    }
    let mut rgba = base.rgba().to_vec();
    let radius = (width / 6).clamp(3, 8) as i32;
    let margin = (radius / 2).max(1);
    let cx = width as i32 - radius - margin;
    let cy = height as i32 - radius - margin;
    // 先画一圈深色描边，再画橙色实心点：浅色和深色图标上都能分辨。
    fill_circle(
        &mut rgba,
        width as i32,
        height as i32,
        cx,
        cy,
        radius + 1,
        [32, 32, 32, 255],
    );
    fill_circle(
        &mut rgba,
        width as i32,
        height as i32,
        cx,
        cy,
        radius,
        [255, 138, 0, 255],
    );
    Some(Image::new_owned(rgba, width, height))
}

fn fill_circle(
    rgba: &mut [u8],
    width: i32,
    height: i32,
    cx: i32,
    cy: i32,
    radius: i32,
    color: [u8; 4],
) {
    let r2 = radius * radius;
    for y in (cy - radius).max(0)..=(cy + radius).min(height - 1) {
        for x in (cx - radius).max(0)..=(cx + radius).min(width - 1) {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy <= r2 {
                let i = ((y * width + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&color);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Counter;

    #[test]
    fn counter_reports_the_new_total_at_every_step() {
        let counter = Counter::new();
        assert_eq!(counter.begin(), 1, "0 → 1");
        assert_eq!(counter.begin(), 2, "1 → 2");
        assert_eq!(counter.end(), 1, "2 → 1");
        assert_eq!(counter.end(), 0, "1 → 0");
        assert_eq!(counter.end(), 0, "已经在 0，不再减，也不下溢");
    }
}
