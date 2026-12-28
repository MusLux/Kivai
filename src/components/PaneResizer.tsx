import { useRef } from "react";
import type { PointerEvent as ReactPointerEvent } from "react";
import { clampWidth } from "../lib/paneWidth";

/**
 * 两栏边缘的拖拽把手。
 *
 * 只做一件事：把指针的横向位移换算成宽度交给上层，范围由上层给的 `min` / `max`
 * 当场夹住——所以拖不过头，也不需要上层再夹一次。
 *
 * `side` 说的是这个把手调的是**哪一栏**，不是把手在屏幕哪边：
 * - `left`：左栏（会话列表），往右拖变宽；
 * - `right`：右栏（记忆/产出），往左拖变宽。
 *
 * 用 Pointer Events（而不是在 window 上挂 mousemove）是因为 WebView2 里拖到
 * 面板外、甚至拖出窗口再回来，`setPointerCapture` 都能继续收到事件；松手时
 * 一定走 `pointerup` / `pointercancel` / `lostpointercapture` 里的一个，光标能复位。
 *
 * 把手本身占 0 宽：两栏直接贴齐，边界由主区/右栏的 1px 边框画（用户
 * 2026-11-10 参照 WorkBuddy 改的——原来留 6px 热区 + 柔和投影，看起来像
 * 两栏之间有条缝）。能抓住的 6px 热区是绝对定位压在边界上的，不参与布局；
 * 圆角也就不用为它让位了。
 */
export function PaneResizer({
  side,
  width,
  min,
  max,
  resetTo,
  onResize,
}: {
  side: "left" | "right";
  /** 当前显示宽度。拖拽开始时记下它，之后按总位移算，拖出范围再往回拖不会有死区。 */
  width: number;
  min: number;
  max: number;
  /** 双击回到的宽度 */
  resetTo: number;
  onResize: (width: number) => void;
}) {
  const drag = useRef<{ x: number; width: number } | null>(null);

  function endDrag(e: ReactPointerEvent<HTMLDivElement>) {
    drag.current = null;
    document.body.style.cursor = "";
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
  }

  return (
    <div
      role="separator"
      aria-orientation="vertical"
      aria-label="拖动调整宽度"
      data-tip="拖动调整宽度，双击恢复默认"
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        e.preventDefault();
        e.currentTarget.setPointerCapture(e.pointerId);
        drag.current = { x: e.clientX, width };
        // 拖到把手外面时光标停在 col-resize，不然一路都在闪。
        document.body.style.cursor = "col-resize";
      }}
      onPointerMove={(e) => {
        const d = drag.current;
        if (!d) return;
        const moved = side === "left" ? e.clientX - d.x : d.x - e.clientX;
        onResize(clampWidth(d.width + moved, min, max));
      }}
      onPointerUp={endDrag}
      onPointerCancel={endDrag}
      onLostPointerCapture={() => {
        drag.current = null;
        document.body.style.cursor = "";
      }}
      onDoubleClick={() => onResize(clampWidth(resetTo, min, max))}
      className="pane-resizer relative z-30 w-0 shrink-0 cursor-col-resize touch-none"
    >
      {/* 6px 热区：左右各压 3px，鼠标不用瞄准 1px 的线也能抓住。只压到
          两栏滚动条那 3px 透明边上，不挡滚动条滑块（滑块离边界还有 3px）。 */}
      <div className="absolute inset-y-0 -left-[3px] w-[6px]" />
      {/* 悬停/拖动时盖在边界那条 1px 静态线上：上下两头透明、中间最浓，
          像一根两头淡出去的竖线，而不是一条生硬的边框。2px 宽、以边界
          为中心各压 1px，左右两侧看起来一样（用户 2026-11-10 要求再粗一点）。 */}
      <span className="pane-resize-line pointer-events-none absolute inset-y-0 -left-px w-[2px]" />
    </div>
  );
}
