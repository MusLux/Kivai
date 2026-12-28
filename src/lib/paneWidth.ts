import { useEffect, useState } from "react";

/**
 * 左右两栏拖拽调整宽度时的范围与持久化。
 *
 * 值是一组 px，不是百分比：这两栏装的是会话名、文件路径和记忆正文，用户对
 * 「多宽够看」的判断是绝对的。窗口缩小时不按比例缩栏，而是把上限往下收
 * （见 `App.tsx` 里的 `leftMaxNow` / `rightMaxNow`）。
 */

/**
 * 240：两栏都展开、窗口正好 1000（自动收起的边界）时，
 * 1000 - 44（工具栏）- 右栏最小 280 - 中间保底 380 = 296，还留得下 240。
 * 窗口最小宽度是 720（`tauri.conf.json`），再窄时侧栏会自动收起成只剩工具栏，
 * 所以左栏的最小值不用跟着继续往下调。
 */
export const LEFT_MIN = 240;
/** 默认 260，往左还能再收 20px；拖到 420 已经能认出很长的会话名 */
export const LEFT_MAX = 420;
export const LEFT_DEFAULT = 260;

export const RIGHT_MIN = 280;
/** 默认 320（原来 384 / w-96；用户 2026-11-11 要求默认再窄一点） */
export const RIGHT_MAX = 640;
export const RIGHT_DEFAULT = 320;

/**
 * 两栏拖满时给中间对话保底留的宽度。
 *
 * 944 - 44（工具栏）- 左栏最小 240 - 右栏最小 280 = 380：两栏都展开时，
 * 窗口缩到 944 也还放得下。窗口最小宽度 720 则靠侧栏自动收起：
 * 720 - 44（工具栏）- 280（右栏）= 396，仍大于这里，所以不会被挤穿。
 */
export const MAIN_MIN = 380;

/** 左侧常驻工具栏的宽度（`Toolbar.tsx` 里的 w-11）。侧边栏是它右边另开的一栏。 */
export const TOOLBAR_WIDTH = 44;

/**
 * 窗口窄到这个宽度以下，侧栏自动收起；再拉回到第二个值以上，自动展开。
 *
 * 两个值之间是死区：只在**跨过**阈值的那一刻动一次，所以拖到边界上不会
 * 一收一展地抖；用户在这条缝里手动点开的侧栏，也不会因为再挪一像素就被
 * 收回去。1000 / 1040 是按默认窗口 1180 和最小宽度 720 之间取的中段——
 * 再窄下去，侧栏（默认 260）就是从中间的对话区里抠出来的了。
 */
export const AUTO_COLLAPSE_AT = 1000;
export const AUTO_EXPAND_AT = 1040;

export function clampWidth(w: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, w));
}

/**
 * 从 localStorage 读一个宽度。读不到、或者存的不是数（手改坏了），就落回默认值；
 * 读到了也再按范围夹一次——旧版本或手改的值可能已经超出现在的范围。
 */
export function readWidth(
  key: string,
  fallback: number,
  min: number,
  max: number,
): number {
  const raw = localStorage.getItem(key);
  if (raw === null) return fallback;
  const n = Number(raw);
  return Number.isFinite(n) ? clampWidth(n, min, max) : fallback;
}

/**
 * 视口宽度，窗口一改就更新。
 *
 * 只用来算「这个宽度下中间还剩多少」：用户把窗口缩窄之后，两栏的上限要跟着收，
 * 否则中间会被挤成一条缝。窗口尺寸不是 React 状态，所以得自己挂监听。
 */
export function useViewportWidth(): number {
  const [width, setWidth] = useState(() => window.innerWidth);

  useEffect(() => {
    let frame = 0;
    const onResize = () => {
      // 一次拖动里 `resize` 事件可能比屏幕刷新还密。以前每个事件都 setState，
      // 整个 App（对话流、侧栏、右侧面板）就跟着每个像素重渲染一遍，窗口
      // 反而追不上鼠标。现在每帧最多更新一次，多出来的事件直接丢掉。
      if (frame) return;
      frame = requestAnimationFrame(() => {
        frame = 0;
        setWidth(window.innerWidth);
      });
    };
    window.addEventListener("resize", onResize);
    return () => {
      window.removeEventListener("resize", onResize);
      if (frame) cancelAnimationFrame(frame);
    };
  }, []);

  return width;
}
