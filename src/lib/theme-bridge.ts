/**
 * 宿主 → 扩展 iframe 的主题快照。
 *
 * 扩展页面是 `sandbox` iframe 里的独立文档，主窗口写在 `<html>` 上的主题变量
 * 不会跨过去，所以由宿主主动 `postMessage` 一份。注入脚本（后端
 * `bridge_script`）收到后把 `vars` 逐条写到它自己的 `<html>` 上，挂上
 * `data-kivai-theme` / `data-kivai-appearance` 两个属性，再派发
 * `kivai-theme-change` 事件；页面也可以 `kivai.theme.get()` / `.subscribe()`。
 *
 * 只传颜色、透明度、字体，**不传背景图的 data URL**：图最大 8 MB，每个
 * iframe 复制一份不划算。想让壁纸透出来的页面把自己的背景留透明即可——宿主
 * 的壁纸就在 iframe 底下。真要拿到图本身（外观工具），走
 * `window.kivai.appearance.get()`。
 *
 * 字段名和后端 `host.rs` 里的注入脚本是一份契约，改这里就要一起改那边。
 */
import type { AppearanceState } from "../types";

export type ThemeName = "light" | "dark";

export interface ThemeSnapshot {
  /** 注入脚本靠这个标记认消息，不要改。 */
  __kivaiTheme: 1;
  theme: ThemeName;
  appearance: {
    active: boolean;
    hasBackground: boolean;
    fit: string;
    opacity: number;
    scrim: number;
    surfaceAlpha: number;
    fontFamily: string | null;
  };
  /** 直接写进 iframe `<html>` 的 CSS 自定义属性。 */
  vars: Record<string, string>;
}

/** 把当前主题读成一份快照。必须在主文档里调用（要读 `<html>` 的计算样式）。 */
export function buildThemeSnapshot(
  theme: ThemeName,
  appearance: AppearanceState | null,
): ThemeSnapshot {
  const style = getComputedStyle(document.documentElement);
  const read = (name: string) => style.getPropertyValue(name).trim();
  const channels = {
    canvas: read("--c-canvas-rgb"),
    panel: read("--c-panel-rgb"),
    // 标题栏 + 左侧常驻工具栏这一圈外框。和面板分开，扩展页面要仿宿主外框时用。
    chrome: read("--c-chrome-rgb"),
    line: read("--c-line-rgb"),
    accentSoft: read("--c-accent-soft-rgb"),
    code: read("--c-code-rgb"),
    tool: read("--c-tool-rgb"),
    hover: read("--c-hover-rgb"),
    selected: read("--c-selected-rgb"),
  };
  const vars: Record<string, string> = {
    // 纯通道：页面要半透明底色时自己拼
    // `rgb(var(--kivai-canvas-rgb) / var(--kivai-surface-alpha))`。
    "--kivai-canvas-rgb": channels.canvas,
    "--kivai-panel-rgb": channels.panel,
    "--kivai-chrome-rgb": channels.chrome,
    "--kivai-line-rgb": channels.line,
    "--kivai-accent-soft-rgb": channels.accentSoft,
    "--kivai-code-rgb": channels.code,
    "--kivai-tool-rgb": channels.tool,
    "--kivai-hover-rgb": channels.hover,
    "--kivai-selected-rgb": channels.selected,
    // 实色成品，拿来就用。
    "--kivai-canvas": "rgb(var(--kivai-canvas-rgb))",
    "--kivai-panel": "rgb(var(--kivai-panel-rgb))",
    "--kivai-chrome": "rgb(var(--kivai-chrome-rgb))",
    "--kivai-line": "rgb(var(--kivai-line-rgb))",
    "--kivai-accent-soft": "rgb(var(--kivai-accent-soft-rgb))",
    "--kivai-code": "rgb(var(--kivai-code-rgb))",
    "--kivai-tool": "rgb(var(--kivai-tool-rgb))",
    "--kivai-hover": "rgb(var(--kivai-hover-rgb))",
    "--kivai-selected": "rgb(var(--kivai-selected-rgb))",
    "--kivai-ink": read("--c-ink"),
    "--kivai-muted": read("--c-muted"),
    "--kivai-accent": read("--c-accent"),
    "--kivai-danger": read("--c-danger"),
    "--kivai-font-ui": read("--font-ui"),
    // 和主窗口 `[data-surface="canvas"]` 用的是同一个数；没应用外观时是 1。
    "--kivai-surface-alpha": String(appearance?.active ? appearance.surfaceAlpha : 1),
  };
  return {
    __kivaiTheme: 1,
    theme,
    appearance: {
      active: appearance?.active ?? false,
      hasBackground: Boolean(appearance?.active && appearance.background),
      fit: appearance?.fit ?? "cover",
      opacity: appearance?.opacity ?? 1,
      scrim: appearance?.scrim ?? 0,
      surfaceAlpha: appearance?.surfaceAlpha ?? 1,
      fontFamily: appearance?.fontFamily ?? null,
    },
    vars,
  };
}

/** 给一个扩展 iframe 推一份当前主题。iframe 还没挂上时静默跳过。 */
export function sendThemeSnapshot(
  frame: HTMLIFrameElement | null,
  theme: ThemeName,
  appearance: AppearanceState | null,
) {
  const target = frame?.contentWindow;
  if (!target) return;
  target.postMessage(buildThemeSnapshot(theme, appearance), "*");
}
