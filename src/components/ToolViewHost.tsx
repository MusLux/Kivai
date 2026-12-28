/**
 * 主窗口里的一个内嵌工具进程。
 *
 * 三种形态，按清单的 `ui.mode` 分，调用方选不了：
 *
 * - `html`（默认）：扩展自己的页面，跑在 `sandbox="allow-scripts"` 的 iframe
 *   里，拿不到 Tauri IPC；`window.kivai` 的消息交给 `dispatchBridge`，由主窗口
 *   做可信代理。`processId` 只来自这个组件的 props，扩展发什么都改不了它。
 * - `terminal`：Kivai 自己画的终端（`TerminalView`）。这个形态下**不加载任何
 *   包里的代码**，扩展也就没有能伸进来的手。
 * - `browser`：Kivai 自己画的浏览器（`BrowserView`）。页面内容由系统 WebView2
 *   渲染成原生子视图，但地址栏、标签页全是 Kivai 画的；同样不加载包里的代码。
 *   它要 `fontScale` 算原生子视图的位置（主 webview 被整体缩放过）。
 *
 * **切到后台不卸载**：非活动时只做透明/不可交互，iframe 和终端会话都继续跑。
 * 不要改成 `display:none`，WebView2 会节流甚至暂停。
 */
import { useEffect, useRef, useState } from "react";
import type { AppearanceState, EmbeddedProcessInfo } from "../types";
import {
  asBridgeRequest,
  dispatchBridge,
  type AppearancePreviewSettings,
  type BridgeHooks,
  type ConfirmPreview,
} from "../lib/extension-bridge";
import { BrowserView, type ManualRequest } from "./BrowserView";
import { TerminalView } from "./TerminalView";
import { ExtensionGlyph } from "./ExtensionGlyph";
import { XIcon } from "./icons";
import type { FontScale } from "../lib/preferences";
import { sendThemeSnapshot, type ThemeName } from "../lib/theme-bridge";

/**
 * 页面自己已经画了「图标 + 工具名称 + ×」那一行的内置工具：主题、MCP 配置。
 * 它们不再由 Kivai 补名称条（用户 2026-12-12 定），否则名字会出现两遍。
 * 其它 HTML 工具（包括自定义扩展工具）没有这条行，由下面的宿主补一条细条。
 */
const SELF_HEADERED_TOOLS = new Set(["kivai_appearance", "kivai_mcp_config"]);

interface ToolViewProps {
  process: EmbeddedProcessInfo;
  active: boolean;
  /**
   * 当前对话会话。只有终端用：新标签页的起点目录跟着当前会话的项目走；
   * 未分组会话回落到设置里的工作目录。HTML 工具和浏览器不看这个值。
   */
  chatSessionId: string | null;
  /**
   * 界面字号档位。只有浏览器用：原生子视图的坐标是 Tauri 的 logical px，
   * 而主 webview 被 `setZoom` 缩放过，所以位置要按这一档的 zoom 换算。
   */
  fontScale: FontScale;
  /**
   * 当前主题和扩展应用的外观。HTML 工具页是独立文档，拿不到主窗口的 CSS
   * 变量，所以每次变化都由这里 `postMessage` 推一份过去（见 `theme-bridge`）。
   */
  theme: ThemeName;
  appearance: AppearanceState | null;
  requestConfirm: (
    process: EmbeddedProcessInfo,
    preview: ConfirmPreview,
  ) => Promise<boolean>;
  onTitle: (processId: string, title: string) => void;
  onClose: (processId: string) => Promise<void>;
  /**
   * 工具页面里的组合键。iframe 是独立文档，按键不会冒到主窗口；bridge 脚本
   * 把候选组合转过来，宿主交给 App 按当前快捷键表判断是否执行。
   */
  onShortcut: (binding: string) => void;
  /**
   * 主题工具拖「浓度」滑块时的临时预览。`settings=null` 摘掉预览。
   * 预览只活在主窗口的 React 状态里，不落盘；进程关掉后由 App 按进程号清。
   */
  onAppearancePreview: (
    processId: string,
    settings: AppearancePreviewSettings | null,
  ) => void;
  /** App 发给浏览器工具的一次打开请求（操作文档或正文链接）；别的进程拿到 null。 */
  manualRequest: ManualRequest | null;
  /** 浏览器已经接过这次请求，App 可以清掉它。 */
  onManualHandled: () => void;
}

export function ToolViewHost(props: ToolViewProps) {
  if (props.process.mode === "terminal") {
    return (
      <TerminalView
        process={props.process}
        active={props.active}
        chatSessionId={props.chatSessionId}
        onClose={() => props.onClose(props.process.processId)}
      />
    );
  }
  if (props.process.mode === "browser") {
    return (
      <BrowserView
        process={props.process}
        active={props.active}
        fontScale={props.fontScale}
        manualRequest={props.manualRequest}
        onManualHandled={props.onManualHandled}
        onClose={() => props.onClose(props.process.processId)}
      />
    );
  }
  return <HtmlToolViewHost {...props} />;
}

function HtmlToolViewHost({
  process,
  active,
  theme,
  appearance,
  requestConfirm,
  onTitle,
  onClose,
  onShortcut,
  onAppearancePreview,
}: ToolViewProps) {
  const frameRef = useRef<HTMLIFrameElement>(null);
  const [status, setStatus] = useState("正在加载工具界面…");
  const [failed, setFailed] = useState(false);

  /**
   * 主题变了就推一份过去。iframe 还没加载完时发出去的消息会跟着文档一起
   * 丢掉，所以 `onLoad` 里还会再推一次——这里负责的是「页面已经开着，
   * 用户又换了主题/外观」。
   *
   * 晚一拍再读：App 里挂 `.dark`、写 `--font-ui` 的 effect 在子组件 effect
   * 之后才跑，当场读会读到上一轮的颜色和字体。
   */
  useEffect(() => {
    const timer = window.setTimeout(() => {
      sendThemeSnapshot(frameRef.current, theme, appearance);
    }, 0);
    return () => window.clearTimeout(timer);
  }, [theme, appearance]);

  // 回调每次渲染都可能换；桥只建一次，通过 ref 读最新值。
  const latest = useRef({
    process,
    requestConfirm,
    onTitle,
    onClose,
    onShortcut,
    onAppearancePreview,
  });
  latest.current = {
    process,
    requestConfirm,
    onTitle,
    onClose,
    onShortcut,
    onAppearancePreview,
  };

  useEffect(() => {
    function onMessage(event: MessageEvent) {
      const frame = frameRef.current;
      if (!frame || event.source !== frame.contentWindow) return;
      // 工具页面里的组合键走单独通道：只转绑定字符串，不经过桥的请求/应答。
      const data = event.data as { __kivaiKeys?: unknown; binding?: unknown } | null;
      if (data && data.__kivaiKeys === 1) {
        if (typeof data.binding === "string") {
          latest.current.onShortcut(data.binding);
        }
        return;
      }
      const req = asBridgeRequest(event.data);
      if (!req) return;
      const {
        process: proc,
        requestConfirm: ask,
        onTitle: title,
        onClose: close,
        onAppearancePreview: preview,
      } = latest.current;
      const hooks: BridgeHooks = {
        capabilities: proc.capabilities,
        processId: proc.processId,
        ask: (preview: ConfirmPreview) => ask(proc, preview),
        onTitle: (next) => title(proc.processId, next),
        onClose: async () => close(proc.processId),
        onAppearancePreview: (settings) => preview(proc.processId, settings),
      };
      void (async () => {
        const reply: Record<string, unknown> = { __kivaiBridge: 1, id: req.id };
        try {
          reply.ok = true;
          reply.result = await dispatchBridge(hooks, req.method, req.params);
        } catch (e) {
          reply.ok = false;
          reply.error = e instanceof Error ? e.message : String(e);
        }
        frame.contentWindow?.postMessage(reply, "*");
      })();
    }
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, []);

  const showTitleBar = !SELF_HEADERED_TOOLS.has(process.extensionId);

  return (
    <div
      className={`absolute inset-0 flex flex-col ${
        active ? "z-10" : "pointer-events-none z-0 opacity-0"
      }`}
      inert={!active}
      aria-hidden={!active}
    >
      {/* 主题、MCP 配置在页面里自带「图标 + 名称 + ×」；其它 HTML 工具没有
          这条行，由宿主补一条同样只有这三项的细条（用户 2026-12-12 定）。 */}
      {showTitleBar && (
        <div className="tool-topbar gap-2 px-3" data-surface="panel">
          <ExtensionGlyph
            icon={process.iconDataUrl}
            kind="tool"
            className="h-4 w-4"
          />
          <span className="min-w-0 flex-1 truncate text-[12px] text-ink">
            {process.title || process.name}
          </span>
          <button
            onClick={() => void onClose(process.processId).catch(() => {})}
            className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-danger"
            aria-label="关闭这个工具进程"
            data-tip="关闭这个工具进程"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>
      )}
      <div className="relative min-h-0 flex-1">
        <iframe
          ref={frameRef}
          src={process.entryUrl}
          title={`${process.name} - 内嵌工具`}
          // 背景留给扩展页面自己决定：它保持透明时，底下的主区域半透明底色
          // 和壁纸就能透出来；这里再铺一层 canvas 会把图闷掉。
          className="h-full w-full border-0 bg-transparent"
          sandbox="allow-scripts"
          referrerPolicy="no-referrer"
          onLoad={() => {
            setFailed(false);
            setStatus("");
            // 页面自己的脚本此时已经跑过，注入的桥也早就在 head 里注册好了。
            sendThemeSnapshot(frameRef.current, theme, appearance);
          }}
          onError={() => {
            setFailed(true);
            setStatus("工具界面加载失败。回到扩展管理器看这一条的错误码。");
          }}
        />
        {status && (
          <div
            className={`pointer-events-none absolute inset-0 flex items-center justify-center bg-canvas px-8 text-center text-[12px] leading-relaxed ${
              failed ? "text-danger" : "text-muted"
            }`}
            // 盖在工具界面上的状态层：换外观时保持近乎不透明，字才看得清。
            data-surface="cover"
          >
            {status}
          </div>
        )}
      </div>
    </div>
  );
}
