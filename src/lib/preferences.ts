/**
 * 界面偏好：主题、字号、快捷键。
 *
 * 这三样都是「这辆车」的偏好，不是某条会话的属性，所以全都存在
 * localStorage 里，和 `kivai.lastModel`、左右栏宽度是同一类。
 *
 * 快捷键单独放一份映射，而不是散在 App 的监听器里写死：设置页要能列出
 * 默认一套、逐条改，全局监听和设置页读的必须是**同一份**，否则改完不生效。
 */

export type ThemeMode = "dark" | "light" | "system";

const THEME_KEY = "kivai.theme";

/**
 * 新装默认**跟随系统**（用户 2026-10-30 定）：第一眼和 Windows 的深浅色
 * 一致，不用先看到一版不合适的深色再去设置里改。用户选过固定档之后，
 * 以存下来的模式为准。
 */
export function readThemeMode(): ThemeMode {
  const v = localStorage.getItem(THEME_KEY);
  return v === "light" || v === "dark" || v === "system" ? v : "system";
}

export function writeThemeMode(mode: ThemeMode) {
  localStorage.setItem(THEME_KEY, mode);
}

// ─────────────────────────── 字号 ───────────────────────────

export type FontScale = "small" | "normal" | "large" | "xlarge";

/**
 * 界面是**整套放大**的（WebView 缩放），不是只放大聊天正文。
 *
 * 字号如果只改 `body`，`text-[13px]` 这类写死的类名一个都不会跟，调了像没调；
 * 逐个改成 rem 又会牵动整个布局。WebView 缩放是浏览器自带的能力，标题栏、
 * 侧栏、输入框一起变大，边界和拖拽区也不会错位。
 */
export const FONT_SCALES: { id: FontScale; label: string; zoom: number }[] = [
  { id: "small", label: "小", zoom: 0.9 },
  { id: "normal", label: "标准", zoom: 1 },
  { id: "large", label: "大", zoom: 1.1 },
  { id: "xlarge", label: "特大", zoom: 1.25 },
];

const FONT_KEY = "kivai.fontScale";

export function readFontScale(): FontScale {
  const v = localStorage.getItem(FONT_KEY);
  return FONT_SCALES.some((s) => s.id === v) ? (v as FontScale) : "normal";
}

export function writeFontScale(scale: FontScale) {
  localStorage.setItem(FONT_KEY, scale);
}

export function fontZoom(scale: FontScale): number {
  return FONT_SCALES.find((s) => s.id === scale)?.zoom ?? 1;
}

// ─────────────────────────── 快捷键 ───────────────────────────

export type ShortcutId =
  | "newSession"
  | "newProject"
  | "searchSessions"
  | "focusComposer"
  | "modelPicker"
  | "viewBack"
  | "viewForward"
  | "sidebar"
  | "outputs"
  | "board"
  | "memory"
  | "extensions"
  | "skills"
  | "agents"
  | "openTerminal"
  | "openBrowser"
  | "openAppearance"
  | "openMcpConfig"
  | "voiceToggle"
  | "nextTool"
  | "prevTool"
  | "settings"
  | "docs"
  | "toggleTheme";

export interface ShortcutDef {
  id: ShortcutId;
  label: string;
  hint: string;
  /** 默认那一套。空串表示默认就没有快捷键。 */
  defaultBinding: string;
}

/**
 * 默认一套。只用应用里真有的动作，不摆「以后可能做」的空位。
 *
 * 全都带 Ctrl 或功能键：单字母/单数字会把输入框里的正常打字吃掉，Shift 单独
 * 也不行（Shift+A 就是大写 A）。
 */
export const SHORTCUT_DEFS: ShortcutDef[] = [
  {
    id: "newSession",
    label: "新建会话",
    hint: "和侧栏的「新对话」一样",
    defaultBinding: "Ctrl+N",
  },
  {
    id: "newProject",
    label: "新建项目",
    hint: "打开新建项目窗口",
    defaultBinding: "Ctrl+Shift+N",
  },
  {
    id: "searchSessions",
    label: "搜索会话",
    hint: "打开左栏搜索框，项目名和会话标题都能搜",
    defaultBinding: "Ctrl+F",
  },
  {
    id: "focusComposer",
    label: "聚焦输入框",
    hint: "不用鼠标点，直接回到输入框",
    defaultBinding: "Ctrl+L",
  },
  {
    id: "modelPicker",
    label: "选择对话模型",
    hint: "和输入框右下角的模型选择一样",
    defaultBinding: "Ctrl+M",
  },
  {
    id: "viewBack",
    label: "上一视图",
    hint: "和标题栏的返回箭头一样",
    defaultBinding: "Alt+Left",
  },
  {
    id: "viewForward",
    label: "下一视图",
    hint: "和标题栏的前进箭头一样",
    defaultBinding: "Alt+Right",
  },
  {
    id: "sidebar",
    label: "收起 / 展开侧边栏",
    hint: "和标题栏左侧的开关一样",
    defaultBinding: "Ctrl+B",
  },
  {
    id: "outputs",
    label: "打开产物",
    hint: "右侧的产物面板",
    defaultBinding: "Ctrl+Shift+O",
  },
  {
    id: "board",
    label: "打开任务看板",
    hint: "所有项目的计划总览",
    defaultBinding: "Ctrl+Shift+B",
  },
  {
    id: "memory",
    label: "打开记忆",
    hint: "右侧的记忆面板",
    defaultBinding: "Ctrl+Shift+M",
  },
  {
    id: "extensions",
    label: "打开扩展",
    hint: "深度AI 关着时会提示先打开",
    defaultBinding: "Ctrl+Shift+E",
  },
  {
    id: "skills",
    label: "打开技能",
    hint: "深度AI 关着时会提示先打开",
    defaultBinding: "Ctrl+Shift+S",
  },
  {
    id: "agents",
    label: "打开子 Agent",
    hint: "深度AI 关着时会提示先打开",
    defaultBinding: "Ctrl+Shift+A",
  },
  {
    id: "openTerminal",
    label: "打开终端",
    hint: "内置的终端工具",
    defaultBinding: "Ctrl+`",
  },
  {
    id: "openBrowser",
    label: "打开浏览器",
    hint: "内置的浏览器工具",
    defaultBinding: "Ctrl+Alt+B",
  },
  {
    id: "openAppearance",
    label: "打开主题",
    hint: "内置的主题工具",
    defaultBinding: "Ctrl+Alt+T",
  },
  {
    id: "openMcpConfig",
    label: "打开 MCP 配置",
    hint: "内置的 MCP 配置工具",
    defaultBinding: "Ctrl+Alt+M",
  },
  {
    id: "voiceToggle",
    label: "语音输入开 / 关",
    hint: "等同点输入框旁的话筒",
    defaultBinding: "Ctrl+Shift+V",
  },
  {
    id: "nextTool",
    label: "切换到下一个工具",
    hint: "在打开的内嵌工具之间轮换",
    defaultBinding: "Ctrl+Tab",
  },
  {
    id: "prevTool",
    label: "切换到上一个工具",
    hint: "在打开的内嵌工具之间轮换",
    defaultBinding: "Ctrl+Shift+Tab",
  },
  {
    id: "settings",
    label: "打开设置",
    hint: "也可以点右上角的齿轮",
    defaultBinding: "Ctrl+,",
  },
  {
    id: "docs",
    label: "操作文档",
    hint: "用浏览器工具打开随包说明书",
    defaultBinding: "F1",
  },
  {
    id: "toggleTheme",
    label: "切换深浅色",
    hint: "从「跟随系统」切走会变成明确的深色或浅色",
    defaultBinding: "Ctrl+Shift+L",
  },
];

export type ShortcutMap = Record<ShortcutId, string>;

const SHORTCUTS_KEY = "kivai.shortcuts.v1";

export function defaultShortcuts(): ShortcutMap {
  return Object.fromEntries(
    SHORTCUT_DEFS.map((d) => [d.id, d.defaultBinding]),
  ) as ShortcutMap;
}

export function readShortcuts(): ShortcutMap {
  const fallback = defaultShortcuts();
  try {
    const raw: unknown = JSON.parse(localStorage.getItem(SHORTCUTS_KEY) ?? "{}");
    if (!raw || typeof raw !== "object") return fallback;
    const saved = raw as Record<string, unknown>;
    for (const def of SHORTCUT_DEFS) {
      const v = saved[def.id];
      if (typeof v === "string") fallback[def.id] = v;
    }
  } catch {
    // 存坏了就整份回落默认：快捷键不是数据，没必要为它报错。
  }
  return fallback;
}

export function writeShortcuts(map: ShortcutMap) {
  localStorage.setItem(SHORTCUTS_KEY, JSON.stringify(map));
}

/** 把按键事件归一成 `Ctrl+Shift+E` 这种形状；不构成合法快捷键时返回 null。 */
export function bindingFromEvent(e: {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
}): string | null {
  const key = normalizeKey(e.key);
  if (!key) return null;
  const fnKey = /^F([1-9]|1\d|2[0-4])$/.test(key);
  // 功能键可以单独用；其余必须带 Ctrl 或 Alt。
  if (!e.ctrlKey && !e.altKey && !fnKey) return null;
  const parts: string[] = [];
  if (e.ctrlKey) parts.push("Ctrl");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");
  parts.push(key);
  return parts.join("+");
}

function normalizeKey(raw: string): string | null {
  // 只按下一个修饰键不算快捷键，等用户把主键也按下去。
  if (
    raw === "Control" ||
    raw === "Alt" ||
    raw === "Shift" ||
    raw === "Meta" ||
    raw === "OS" ||
    raw === "AltGraph"
  ) {
    return null;
  }
  if (raw.startsWith("Arrow")) return raw.slice(5);
  if (raw === "Escape" || raw === "Esc") return "Esc";
  if (raw === " ") return "Space";
  // `+` 是分隔符本身，收进来会让存下来的字符串没法拆回去。
  if (raw === "+") return null;
  if (raw.length === 1) return raw.toUpperCase();
  if (/^F\d{1,2}$/i.test(raw)) return raw.toUpperCase();
  return raw;
}

/** 显示成 `Ctrl + Shift + E` 里的那种紧凑写法；空串显示「未设置」。 */
export function formatBinding(binding: string): string {
  if (!binding) return "未设置";
  const at = binding.lastIndexOf("+");
  if (at === -1) return binding;
  const mods = binding.slice(0, at).split("+");
  const key = binding.slice(at + 1);
  return [...mods, key === "Space" ? "空格" : key].join(" + ");
}

/** 这个组合键是否已经被别的动作占用；返回占用的那一条。 */
export function shortcutConflict(
  map: ShortcutMap,
  binding: string,
  except: ShortcutId,
): ShortcutDef | null {
  if (!binding) return null;
  return SHORTCUT_DEFS.find((d) => d.id !== except && map[d.id] === binding) ?? null;
}
