/**
 * 把扩展工具应用的外观写到 `<html>` 的属性和 CSS 变量上。
 *
 * 主窗口（`App.tsx`）和小对话浮窗（`FloatChat.tsx`）共用这一份：两边读同一
 * 份后端外观、写同一组变量，底色 / 背景图 / 遮罩 / 字体才不会各缺一块
 * （用户 2026-12-22 定：主窗口外观变化时浮窗跟着变）。
 *
 * `active=false` 时把上一轮写过的变量全部摘掉——「恢复默认」之后必须回到
 * 和没装工具时一样的界面。`density` 是主题工具拖「浓度」滑块时的临时预览
 * 值（只有主窗口有），不传就用已应用的值。
 */
import type { AppearanceState } from "../types";

export interface AppearanceDensity {
  opacity: number;
  scrim: number;
  surfaceAlpha: number;
}

export function applyAppearance(
  appearance: AppearanceState | null,
  density?: AppearanceDensity | null,
): void {
  const root = document.documentElement;
  if (!appearance?.active) {
    root.removeAttribute("data-kivai-appearance");
    root.removeAttribute("data-kivai-appearance-image");
    for (const name of [
      "--kivai-bg-image",
      "--kivai-bg-size",
      "--kivai-bg-repeat",
      "--kivai-bg-opacity",
      "--kivai-scrim",
      "--kivai-surface-alpha",
      "--font-ui",
    ]) {
      root.style.removeProperty(name);
    }
    return;
  }
  root.setAttribute("data-kivai-appearance", "on");
  if (appearance.background) {
    // data URL 只有 base64 字符，放进引号里不会截断声明。
    root.style.setProperty("--kivai-bg-image", `url("${appearance.background}")`);
    root.setAttribute("data-kivai-appearance-image", "on");
  } else {
    root.style.removeProperty("--kivai-bg-image");
    root.removeAttribute("data-kivai-appearance-image");
  }
  const fit = appearance.fit;
  root.style.setProperty(
    "--kivai-bg-size",
    fit === "cover" ? "cover" : fit === "contain" ? "contain" : "auto",
  );
  root.style.setProperty(
    "--kivai-bg-repeat",
    fit === "repeat" ? "repeat" : "no-repeat",
  );
  root.style.setProperty(
    "--kivai-bg-opacity",
    String(density ? density.opacity : appearance.opacity),
  );
  root.style.setProperty(
    "--kivai-scrim",
    String(density ? density.scrim : appearance.scrim),
  );
  root.style.setProperty(
    "--kivai-surface-alpha",
    String(density ? density.surfaceAlpha : appearance.surfaceAlpha),
  );
  if (appearance.fontFamily) {
    // 后端已经把分号/括号之类会拼出第二条声明的字符过滤掉了；这里补系统兜底，
    // 用户写的字体没装时正文仍然是原来的观感。
    root.style.setProperty(
      "--font-ui",
      `${appearance.fontFamily}, "Segoe UI", "Microsoft YaHei UI", system-ui, sans-serif`,
    );
  } else {
    root.style.removeProperty("--font-ui");
  }
}
