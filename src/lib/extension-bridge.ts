/**
 * 扩展 iframe 和 Kivai 之间的桥接调度。
 *
 * 独立窗口宿主页和主窗口里的内嵌工具共用这一份：消息格式、方法白名单、
 * 动作确认流程、Tauri 命令参数都只写一次。两种形态的差别只有三件事：
 * 确认框长在哪儿、标题改到哪里、关掉时由谁收尾，分别由调用方传进来的
 * `ask` / `onTitle` / `onClose` 决定。
 *
 * **参数只逐个字段构造**：iframe 发来的 `params` 是一个不可信对象，绝不能
 * 展开进 invoke 参数里。`processId` 也永远来自宿主组件的闭包，扩展发什么都
 * 改不了它。
 */
import { invoke } from "@tauri-apps/api/core";

/** 截图/读图一类原生动作带回的图片。data URL，可直接当 `img.src`。 */
export type UiImage = {
  mime: string;
  dataUrl: string;
};

export type UiCallResult = {
  status: "done" | "confirm" | "denied";
  token: string | null;
  message: string | null;
  summary: string | null;
  preview: string | null;
  existing: string | null;
  images: UiImage[];
};

export type BridgeRequest = {
  __kivaiBridge: 1;
  id: number;
  method: string;
  params: Record<string, unknown>;
};

/** 确认框要展示的内容。扩展内容一律当纯文本。 */
export type ConfirmPreview = {
  summary: string;
  preview: string | null;
  existing: string | null;
};

/**
 * 主题工具「浓度」三项的实时预览值。
 *
 * 它只是主窗口上的临时覆盖层：不写 `config.json`、不发后端事件，工具一关
 * 或点「应用」/「取消」就摘掉。范围与 `appearance.rs` 的 MIN/MAX 一致。
 */
export type AppearancePreviewSettings = {
  opacity: number;
  scrim: number;
  surfaceAlpha: number;
};

export interface BridgeHooks {
  /** 这个包声明的公开能力；内嵌进程和独立窗口都用它做第一道检查。 */
  capabilities: string[];
  /** 内嵌进程的能力凭据。独立窗口没有，命令参数里也不会出现。 */
  processId?: string;
  /** 摆一个确认框，返回用户是否允许。 */
  ask: (preview: ConfirmPreview) => Promise<boolean>;
  /** 后端接受新标题之后同步本地界面。 */
  onTitle: (title: string) => void;
  /** 关掉当前宿主（独立窗口 = 真关窗；内嵌 = 移除进程并回对话）。 */
  onClose: () => Promise<void>;
  /**
   * 把「浓度」预览盖到主窗口上；`null` = 摘掉预览、回到已应用的外观。
   *
   * 只有主窗口里的内嵌工具能预览（主窗口的 CSS 变量在那边）；独立工具窗口
   * 没有这一层，不实现即可，调用会得到一条明确的报错。
   */
  onAppearancePreview?: (settings: AppearancePreviewSettings | null) => void;
}

/** 从 iframe 消息里取出合法请求；不合法就丢掉。 */
export function asBridgeRequest(data: unknown): BridgeRequest | null {
  if (!data || typeof data !== "object") return null;
  const raw = data as Record<string, unknown>;
  if (raw.__kivaiBridge !== 1) return null;
  if (typeof raw.id !== "number" || !Number.isFinite(raw.id)) return null;
  if (typeof raw.method !== "string") return null;
  const params =
    raw.params && typeof raw.params === "object" && !Array.isArray(raw.params)
      ? (raw.params as Record<string, unknown>)
      : {};
  return {
    __kivaiBridge: 1,
    id: raw.id,
    method: raw.method,
    params,
  };
}

function withProcess<T extends Record<string, unknown>>(
  hooks: BridgeHooks,
  args: T,
): T & { processId?: string } {
  return hooks.processId ? { ...args, processId: hooks.processId } : args;
}

function requireMcp(hooks: BridgeHooks) {
  if (!hooks.capabilities.includes("mcp.manage")) {
    throw new Error("这个工具没有 MCP 管理权限。");
  }
}

/** 只挑认识的字段，数值必须真的是数字；扩展发来的对象一律当不可信。 */
function appearanceSettings(raw: unknown): Record<string, unknown> {
  const source =
    raw && typeof raw === "object" && !Array.isArray(raw)
      ? (raw as Record<string, unknown>)
      : {};
  const settings: Record<string, unknown> = {};
  if (typeof source.background === "string") {
    settings.background = source.background === "none" ? "none" : "keep";
  }
  if (typeof source.fit === "string") settings.fit = source.fit;
  for (const key of ["opacity", "scrim", "surfaceAlpha"] as const) {
    if (typeof source[key] === "number" && Number.isFinite(source[key])) {
      settings[key] = source[key];
    }
  }
  // 空串 = 去掉自定义字体；null 也按去掉处理。
  if (source.fontFamily === null) settings.fontFamily = "";
  else if (typeof source.fontFamily === "string") {
    settings.fontFamily = source.fontFamily;
  }
  return settings;
}

/** 三项必须都是有限数字才预览；缺一项就当作「摘掉预览」。 */
function appearancePreviewSettings(raw: unknown): AppearancePreviewSettings | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const source = raw as Record<string, unknown>;
  const read = (key: "opacity" | "scrim" | "surfaceAlpha"): number | null => {
    const value = source[key];
    return typeof value === "number" && Number.isFinite(value) ? value : null;
  };
  const opacity = read("opacity");
  const scrim = read("scrim");
  const surfaceAlpha = read("surfaceAlpha");
  if (opacity === null || scrim === null || surfaceAlpha === null) return null;
  // 夹到和后端写入时一致的安全区间（见 appearance.rs 顶部常量）。
  return {
    opacity: Math.min(1, Math.max(0.3, opacity)),
    scrim: Math.min(0.9, Math.max(0, scrim)),
    surfaceAlpha: Math.min(0.98, Math.max(0.55, surfaceAlpha)),
  };
}

/** 执行一条桥方法。抛出的错误会原样回到扩展的 Promise。 */
export async function dispatchBridge(
  hooks: BridgeHooks,
  method: string,
  params: Record<string, unknown>,
): Promise<unknown> {
  switch (method) {
    case "action":
      return callWithConfirm(
        hooks,
        "extension_ui_action",
        { actionId: String(params.id ?? ""), input: params.input ?? {} },
        (result) => result.message,
      );
    // 转发给原生工具。返回 `{ text, images }`：截图/读图的图片直接给 iframe，
    // 不进对话历史。工具名和参数原样交给后端校验，这里不替它判范围。
    case "native": {
      const tool = String(params.tool ?? "");
      if (!tool) throw new Error("kivai.native 缺少工具名。");
      return callWithConfirm(
        hooks,
        "extension_ui_native",
        { tool, args: params.args ?? {} },
        (result) => ({
          text: result.message,
          images: result.images ?? [],
        }),
      );
    }
    // 运行程序。options 只认 cwd / mode，后端会拒掉别的键。
    case "run": {
      const program = String(params.program ?? "");
      if (!program) throw new Error("kivai.run 缺少程序名。");
      const args = Array.isArray(params.args)
        ? params.args.map((arg) => String(arg))
        : [];
      const options =
        params.options &&
        typeof params.options === "object" &&
        !Array.isArray(params.options)
          ? (params.options as Record<string, unknown>)
          : {};
      return callWithConfirm(
        hooks,
        "extension_ui_run",
        { program, args, options },
        (result) => result.message,
      );
    }
    case "setTitle": {
      const title = String(params.title ?? "");
      const accepted = await invoke<string>(
        hooks.processId ? "embedded_process_set_title" : "extension_window_set_title",
        withProcess(hooks, { title }),
      );
      hooks.onTitle(accepted);
      return accepted;
    }
    case "close":
      await hooks.onClose();
      return null;
    case "storageGet":
      return invoke<string | null>(
        "extension_storage_get",
        withProcess(hooks, { key: String(params.key ?? "") }),
      );
    case "storageSet":
      return invoke(
        "extension_storage_set",
        withProcess(hooks, {
          key: String(params.key ?? ""),
          value: String(params.value ?? ""),
        }),
      );
    // MCP 管理方法只对声明了公开能力 `mcp.manage` 的包开放。这里的检查只是
    // 第一道；后端每个命令还会按宿主再验一次（宿主登记 + 清单能力）。
    case "mcpConfigRead":
      requireMcp(hooks);
      return invoke("mcp_config_read", withProcess(hooks, {}));
    case "mcpServerSave":
      requireMcp(hooks);
      return invoke("mcp_server_save", withProcess(hooks, { input: params.input }));
    case "mcpServerDelete":
      requireMcp(hooks);
      return invoke(
        "mcp_server_delete",
        withProcess(hooks, {
          name: String(params.name ?? ""),
          removeAllow: Boolean(params.removeAllow),
        }),
      );
    case "mcpServerSetEnabled":
      requireMcp(hooks);
      return invoke(
        "mcp_server_set_enabled",
        withProcess(hooks, {
          name: String(params.name ?? ""),
          enabled: Boolean(params.enabled),
        }),
      );
    case "mcpServerTest":
      requireMcp(hooks);
      return invoke("mcp_server_test", withProcess(hooks, { input: params.input }));
    case "mcpAllowRemove":
      requireMcp(hooks);
      return invoke(
        "mcp_allow_remove",
        withProcess(hooks, { rule: String(params.rule ?? "") }),
      );
    // 只读状态：MCP 配置窗口显示「Kivai 作为服务端」的那一块。开关不在这里，
    // 所以没有对应的写命令。
    case "relayInfo":
      requireMcp(hooks);
      return invoke("relay_info");
    case "relayDirOpen":
      requireMcp(hooks);
      return invoke("relay_dir_open", withProcess(hooks, {}));
    case "mcpConfigOpen":
      requireMcp(hooks);
      return invoke("mcp_config_open", withProcess(hooks, {}));
    case "mcpLocalEnvSave":
      requireMcp(hooks);
      return invoke(
        "mcp_local_env_save",
        withProcess(hooks, {
          serverName: String(params.serverName ?? ""),
          env: Array.isArray(params.env) ? params.env : [],
        }),
      );
    case "mcpPluginTest":
      requireMcp(hooks);
      return invoke(
        "mcp_plugin_test",
        withProcess(hooks, { serverName: String(params.serverName ?? "") }),
      );
    case "mcpPluginConfigOpen":
      requireMcp(hooks);
      return invoke(
        "mcp_plugin_config_open",
        withProcess(hooks, { serverName: String(params.serverName ?? "") }),
      );
    // 界面外观：所有工具都能调，后端只验「调用窗口属于一个工具」。返回的状态里
    // `background` 是 data URL，工具可以直接当预览图用。
    case "appearanceGet":
      return invoke("extension_ui_appearance_get", withProcess(hooks, {}));
    case "appearanceUpload":
      return invoke(
        "extension_ui_appearance_upload",
        withProcess(hooks, { dataUrl: String(params.dataUrl ?? "") }),
      );
    case "appearanceRemoveBackground":
      return invoke(
        "extension_ui_appearance_remove_background",
        withProcess(hooks, {}),
      );
    case "appearanceApply":
      return invoke(
        "extension_ui_appearance_apply",
        withProcess(hooks, { settings: appearanceSettings(params.settings) }),
      );
    // 只预览，不落盘：值直接交给主窗口的 React 状态，工具关掉/取消/应用后
    // 由宿主摘掉。独立工具窗口没有主窗口这一层，明确拒绝而不是悄悄成功。
    case "appearancePreview":
      if (!hooks.onAppearancePreview) {
        throw new Error("外观预览只能在主窗口的内嵌工具里使用。");
      }
      hooks.onAppearancePreview(appearancePreviewSettings(params.settings));
      return null;
    case "appearanceReset":
      return invoke(
        "extension_ui_appearance_reset",
        withProcess(hooks, {}),
      );
    default:
      throw new Error(`不认识的扩展桥方法：${method}`);
  }
}

/**
 * 三种 UI 调用共用的「问一次、再执行」流程。`done` 决定这次调用的返回值形状：
 * 清单动作和 run 只回文本，native 额外带回图片。
 *
 * 需要确认时后端回 `confirm` + token，这里摆确认框，用户点允许后调
 * `extension_ui_confirm`。UI 路径不咨询确认策略，也不发本轮授权。
 */
async function callWithConfirm<T>(
  hooks: BridgeHooks,
  command: string,
  args: Record<string, unknown>,
  done: (result: UiCallResult) => T,
): Promise<T> {
  const first = await invoke<UiCallResult>(command, withProcess(hooks, args));
  if (first.status === "done") return done(first);
  if (first.status === "denied") throw new Error(first.message ?? "动作被拒绝。");
  if (!first.token) throw new Error("确认 token 丢失。");

  const allowed = await hooks.ask({
    summary: first.summary ?? "扩展要执行一个动作",
    preview: first.preview,
    existing: first.existing,
  });
  const result = await invoke<UiCallResult>(
    "extension_ui_confirm",
    withProcess(hooks, { token: first.token, allow: allowed }),
  );
  if (result.status === "done") return done(result);
  throw new Error(result.message ?? "动作被拒绝。");
}
