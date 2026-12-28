/**
 * 品牌字「Kivai」。
 *
 * 侧栏和首屏共用这一份：两处原来各写了一遍 `font-semibold tracking-wide`，
 * 改一处另一处必然走样。字形、渐变和字距都放在 `index.css` 的 `.wordmark`
 * 里，调用方只决定字号（用户 2026-10-27 要求加粗、更有设计感）。
 */
export function KivaiWordmark({ className = "" }: { className?: string }) {
  return <span className={`wordmark ${className}`}>Kivai</span>;
}
