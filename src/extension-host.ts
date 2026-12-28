/**
 * 工具窗口的宿主页。
 *
 * 这一页属于 Kivai，不属于扩展。它做四件事：
 * 1. 画自己的标题栏（窗口是无边框的）；
 * 2. 用 `sandbox="allow-scripts"` 的 iframe 装扩展的 `ui/`；
 * 3. 把 iframe 里 `window.kivai` 的消息转成 Tauri 命令；
 * 4. 写/HTTP 动作的确认框。
 *
 * 扩展字符串（文件内容、摘要）一律走 textContent，绝不拼 innerHTML——
 * 确认框里摆的是磁盘上的真实内容，拼 HTML 等于让被写入的文件执行脚本。
 */
import { invoke } from "@tauri-apps/api/core";
import {
  asBridgeRequest,
  dispatchBridge,
  type BridgeHooks,
  type ConfirmPreview,
} from "./lib/extension-bridge";
import { sendThemeSnapshot } from "./lib/theme-bridge";
import { bindingFromEvent } from "./lib/preferences";
import "./extension-host.css";

// 主窗口把主题存在同一个 origin 的 localStorage 里；工具窗口跟着它走，
// 不然主界面深色、扩展窗口白得刺眼。没存过（新装）时和主窗口一样跟随系统；
// 用户在主窗口改主题或切换系统深浅色时，已经开着的工具窗口也跟着换。
const themeQuery = window.matchMedia("(prefers-color-scheme: dark)");
function applyTheme() {
  const mode = localStorage.getItem("kivai.theme");
  const dark = mode === "dark" || (mode !== "light" && themeQuery.matches);
  document.documentElement.classList.toggle("dark", dark);
}
applyTheme();
themeQuery.addEventListener("change", applyTheme);
window.addEventListener("storage", applyTheme);

type WindowInfo = {
  extensionId: string;
  name: string;
  title: string;
  entryUrl: string;
  icon: string | null;
  windowLabel: string;
  capabilities: string[];
};

const root = document.getElementById("root") as HTMLDivElement;
root.className = "host";

const titleBar = document.createElement("div");
titleBar.className = "titlebar";
titleBar.addEventListener("mousedown", (e) => {
  if (e.button !== 0) return;
  if ((e.target as HTMLElement).closest("button")) return;
  void invoke("extension_window_start_drag").catch(() => {});
});

const titleText = document.createElement("span");
titleText.className = "titlebar-title";
titleBar.appendChild(titleText);

const spacer = document.createElement("span");
spacer.className = "titlebar-spacer";
titleBar.appendChild(spacer);

const minBtn = button("─", "titlebar-button", "最小化");
minBtn.addEventListener("click", () => {
  void invoke("extension_window_minimize").catch(() => {});
});
const closeBtn = button("✕", "titlebar-button titlebar-close", "关闭");
closeBtn.addEventListener("click", () => {
  void invoke("extension_window_close").catch(() => {});
});
titleBar.append(minBtn, closeBtn);

const body = document.createElement("div");
body.className = "host-body";

const status = document.createElement("div");
status.className = "host-status";
status.textContent = "正在加载扩展…";

const frame = document.createElement("iframe");
frame.className = "host-frame";
frame.setAttribute("sandbox", "allow-scripts");
frame.setAttribute("referrerpolicy", "no-referrer");
frame.setAttribute("title", "工具界面");

root.append(titleBar, body);
body.append(status, frame);

/**
 * 把宿主页现在的深浅色推给扩展页面。独立窗口不跟随扩展应用的外观（背景图 /
 * 字体 / 透明度只在主窗口生效），所以这里 `appearance` 传 `null`——页面拿到
 * 的是纯浅色/深色配色。内嵌工具由 `ToolViewHost` 推完整快照。
 */
function pushTheme() {
  const dark = document.documentElement.classList.contains("dark");
  sendThemeSnapshot(frame, dark ? "dark" : "light", null);
}
// 上面那两个监听器先注册、负责切 `.dark`，这里后注册、负责推快照。
themeQuery.addEventListener("change", pushTheme);
window.addEventListener("storage", pushTheme);

let info: WindowInfo | null = null;
let hooks: BridgeHooks | null = null;

function button(text: string, className: string, aria: string): HTMLButtonElement {
  const b = document.createElement("button");
  b.type = "button";
  b.className = className;
  b.textContent = text;
  b.setAttribute("aria-label", aria);
  b.title = aria;
  return b;
}

function el(tag: string, className?: string, text?: string): HTMLElement {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

async function boot() {
  const id = new URLSearchParams(location.search).get("id");
  if (!id) {
    fail("缺少扩展 id。");
    return;
  }
  try {
    info = await invoke<WindowInfo>("extension_window_info");
  } catch (e) {
    fail(String(e));
    return;
  }
  document.title = info.title;
  titleText.textContent = info.title;
  hooks = {
    capabilities: info.capabilities,
    ask: (preview) => withConfirmLock(() => showConfirm(preview)),
    onTitle: (title) => {
      titleText.textContent = title;
      document.title = title;
    },
    onClose: async () => {
      await invoke("extension_window_close");
    },
  };
  frame.title = `${info.name} - 工具`;
  status.textContent = "正在加载扩展界面…";
  frame.addEventListener("load", () => {
    status.hidden = true;
    pushTheme();
  });
  frame.addEventListener("error", () => {
    status.hidden = false;
    status.textContent = "扩展界面加载失败。回到 Kivai 管理器看这一条的错误码。";
  });
  frame.src = info.entryUrl;
}

function fail(message: string) {
  status.hidden = false;
  status.className = "host-status host-status-error";
  status.textContent = message;
  frame.remove();
}

window.addEventListener("message", (event) => {
  if (!hooks || event.source !== frame.contentWindow) return;
  // 工具页面里的组合键转给主窗口：这是个独立 webview，keydown 到不了那边。
  const data = event.data as { __kivaiKeys?: unknown; binding?: unknown } | null;
  if (data && data.__kivaiKeys === 1) {
    if (typeof data.binding === "string") {
      void invoke("extension_shortcut_forward", { binding: data.binding }).catch(
        () => {},
      );
    }
    return;
  }
  const req = asBridgeRequest(event.data);
  if (!req) return;
  void handle(req);
});

async function handle(req: ReturnType<typeof asBridgeRequest>) {
  if (!req || !hooks) return;
  const reply: Record<string, unknown> = { __kivaiBridge: 1, id: req.id };
  try {
    reply.ok = true;
    reply.result = await dispatchBridge(hooks, req.method, req.params);
  } catch (e) {
    reply.ok = false;
    reply.error = e instanceof Error ? e.message : String(e);
  }
  if (frame.contentWindow) {
    frame.contentWindow.postMessage(reply, "*");
  }
}

/**
 * 同一时刻只摆一个确认框。扩展可以连着发几个 action，栈起来的框会让用户
 * 在没看清当前这个的情况下点到另一个。
 */
/** 宿主页自己的确认框开着时，不把按键转给主窗口（和设置页开着时的规则一致）。 */
let confirmOpen = false;

let confirmLock: Promise<unknown> = Promise.resolve();
function withConfirmLock<T>(fn: () => Promise<T>): Promise<T> {
  const run = confirmLock.then(fn, fn);
  confirmLock = run.then(
    () => undefined,
    () => undefined,
  );
  return run;
}

function showConfirm({ summary, preview, existing }: ConfirmPreview): Promise<boolean> {
  return new Promise((resolve) => {
    const overlay = el("div", "confirm-overlay");
    const dialog = el("div", "confirm-dialog");
    dialog.setAttribute("role", "dialog");
    dialog.setAttribute("aria-modal", "true");

    dialog.appendChild(el("div", "confirm-title", "确认扩展操作"));
    dialog.appendChild(el("div", "confirm-summary", summary));

    if (existing !== null) {
      dialog.appendChild(el("div", "confirm-label", "会被替换掉的旧内容"));
      const old = el("pre", "confirm-pre confirm-old");
      old.textContent = existing;
      dialog.appendChild(old);
    }
    if (preview !== null) {
      dialog.appendChild(el("div", "confirm-label", existing !== null ? "将要写入的内容" : "内容"));
      const pre = el("pre", "confirm-pre");
      pre.textContent = preview;
      dialog.appendChild(pre);
    }

    const actions = el("div", "confirm-actions");
    const deny = button("拒绝", "confirm-button confirm-deny", "拒绝");
    const allow = button("允许", "confirm-button confirm-allow", "允许");
    actions.append(deny, allow);
    dialog.appendChild(actions);

    let done = false;
    const finish = (value: boolean) => {
      if (done) return;
      done = true;
      confirmOpen = false;
      document.removeEventListener("keydown", onKey, true);
      overlay.remove();
      resolve(value);
    };
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape") {
        e.preventDefault();
        finish(false);
      }
    }
    deny.addEventListener("click", () => finish(false));
    allow.addEventListener("click", () => finish(true));
    document.addEventListener("keydown", onKey, true);

    overlay.appendChild(dialog);
    root.appendChild(overlay);
    confirmOpen = true;
    allow.focus();
  });
}

/**
 * 宿主页自己的按键也要转：点过标题栏之后焦点在宿主页上，keydown 同样到不了
 * 主窗口。工具页面里的按键由注入的 bridge 脚本上报，两条路都落到同一个
 * `extension_shortcut_forward`，是否执行由主窗口按快捷键表决定。
 */
window.addEventListener("keydown", (e) => {
  if (e.defaultPrevented || e.isComposing || confirmOpen) return;
  const binding = bindingFromEvent(e);
  if (!binding) return;
  void invoke("extension_shortcut_forward", { binding }).catch(() => {});
});

void boot();
