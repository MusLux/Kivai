/**
 * 主窗口里的终端。**界面完全是 Kivai 自己画的**，加载的代码里没有一行来自扩展包。
 *
 * 它和 `ToolViewHost` 的 iframe 那一条是平行的两条路：`ui.mode = "terminal"` 的
 * 进程在这里渲染，`ui.mode = "html"` 的进程在沙箱 iframe 里渲染。扩展包拿不到
 * 这个组件，也就拿不到它身后的那些命令——那四个命令只接主窗口 + 内置终端进程。
 *
 * 一个窗口 = 一个内嵌进程，里面可以开多个标签页，每个标签页是一个 ConPTY 会话。
 * 切到别的标签页、或者切回对话，会话都还在后台跑（`TerminalPane` 只是被隐藏，
 * 不卸载）。**关掉最后一个标签页 = 关闭整个工具进程**（用户 2026-12-12 定），
 * 所以这里没有「没有标签页」的空态。
 */
import { useEffect, useRef, useState } from "react";
import { Terminal, type IBufferLine, type ITheme } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import type {
  EmbeddedProcessInfo,
  TerminalSessionInfo,
  TerminalShell,
} from "../types";
import { api } from "../lib/ipc";
import {
  attachTerminal,
  encodeBase64,
  forgetTerminal,
  startTerminalBus,
} from "../lib/terminal-bus";
import { PlusIcon, XIcon } from "./icons";

const SHELLS: { value: TerminalShell; label: string }[] = [
  { value: "powershell", label: "PowerShell" },
  { value: "cmd", label: "cmd" },
];

function shellLabel(shell: TerminalShell): string {
  return SHELLS.find((s) => s.value === shell)?.label ?? shell;
}

/** 没有程序标题时的默认标签名：`PowerShell 1`、`cmd 2`。 */
function defaultLabel(shell: TerminalShell, num: number): string {
  return `${shellLabel(shell)} ${num}`;
}

/**
 * 壳启动时会通过 OSC 0/2 把标题设成自己的 exe 路径（cmd 发的是
 * `C:\Windows\system32\cmd.exe`，PowerShell 是 ...\powershell.exe）。
 * 这不是用户想看的标题，认出来以后只显示壳的名字（`PowerShell` / `cmd`，
 * 不带编号）。
 * 只比文件名：目录、大小写、Windows 提权时的「Administrator: 」前缀都不管；
 * PowerShell 7 的 `pwsh.exe` 也算。
 */
function isShellSelfTitle(title: string, shell: TerminalShell): boolean {
  const name = title.split(/[\\/]/).pop()?.toLowerCase() ?? "";
  return shell === "cmd"
    ? name === "cmd.exe"
    : name === "powershell.exe" || name === "pwsh.exe";
}

/** 纯分隔线（`──────`）：用来判断输入区到哪里结束。反色假光标只在第一条
 *  分隔线以上的输入区里找，避免扫到下方提示行里的反色元素。 */
function isSeparatorLine(line: IBufferLine | undefined): boolean {
  if (!line) return false;
  let text = "";
  for (let x = 0; x < line.length; x++) {
    const ch = line.getCell(x)?.getChars() ?? "";
    if (ch === "" || ch === " ") break;
    text += ch;
  }
  return text.length >= 5 && /^[─━═-]+$/.test(text);
}

/**
 * 中文输入锚点。一些 TUI 只在输入行画一个反色的假光标，硬件光标却常被停到
 * 下方提示行末尾（每帧重绘收尾 `\x1b[row;colH` 过去后就不再动）。
 * xterm 的 IME 定位跟的是硬件光标，候选框和拼音串就会整串跑到提示行末尾
 * （xtermjs/xterm.js#5734）。组字期间改为钉到输入行的反色块：
 * - 硬件光标本身就在反色块上（普通 shell、从输入状态重新聚焦后）：直接用；
 * - 否则从硬件光标往上找以 `❯`/`>` 开头的输入行，在它下面、不越过第一条
 *   分隔线的范围里找最后一个反色格子（假光标）。
 * 找不到返回 null，调用方保持原来的硬件光标行为。
 */
function resolveImeCell(term: Terminal): { x: number; y: number } | null {
  const buffer = term.buffer.active;
  const cols = term.cols;
  const rows = term.rows;
  const lineAt = (y: number) => buffer.getLine(buffer.viewportY + y);
  const cursorY = buffer.baseY + buffer.cursorY - buffer.viewportY;
  if (cursorY < 0 || cursorY >= rows) return null;

  const cursorX = Math.min(buffer.cursorX, cols - 1);
  if (lineAt(cursorY)?.getCell(cursorX)?.isInverse()) {
    return { x: buffer.cursorX, y: cursorY };
  }

  // 往上找输入行。多行输入时光标离提示行可能有十几行，留 40 行余量。
  let promptY = -1;
  for (let y = cursorY; y >= 0 && y >= cursorY - 40; y--) {
    const line = lineAt(y);
    if (!line) continue;
    let first = "";
    for (let x = 0; x < cols; x++) {
      const ch = line.getCell(x)?.getChars() ?? "";
      if (ch !== "" && ch !== " ") {
        first = ch;
        break;
      }
    }
    if (first === "❯" || first === ">" || first === "›") {
      promptY = y;
      break;
    }
  }
  if (promptY < 0) return null;

  let best: { x: number; y: number } | null = null;
  for (let y = promptY; y < rows && y <= promptY + 12; y++) {
    if (y > promptY && isSeparatorLine(lineAt(y))) break;
    const line = lineAt(y);
    if (!line) break;
    for (let x = 0; x < cols; x++) {
      const cell = line.getCell(x);
      if (cell?.isInverse() && cell.getChars() !== "") best = { x, y };
    }
  }
  return best;
}

/**
 * 配色跟应用主题走：终端底色直接用画布色，看起来像嵌在界面里，而不是贴了一块
 * 黑方框。深色下用偏亮的青色光标，和强调色一致。
 */
const DARK_THEME: ITheme = {
  // 跟着深色主题的画布色走（2026-10-29 改为中性灰 #141414），
  // 终端才不会像界面里贴了一块偏蓝的黑方框。
  background: "#141414",
  foreground: "#e8e8e8",
  cursor: "#38bdf8",
  cursorAccent: "#141414",
  selectionBackground: "#1e3a4a",
};

const LIGHT_THEME: ITheme = {
  background: "#ffffff",
  foreground: "#1b1f27",
  cursor: "#0e7490",
  cursorAccent: "#ffffff",
  selectionBackground: "#cfeefb",
  // 白底不能沿用默认的 ANSI 调色板：PowerShell 的语法高亮用的是亮色
  // （命令 `\e[93m`、变量 `\e[92m`），默认 brightYellow 是近乎白的浅黄，
  // 在白底上等于看不见——用户实测「输入的命令看不清」。下面这套是给浅色
  // 背景调的，**亮色反而更深**；`brightWhite` 直接给了近黑，否则粗体字消失。
  black: "#383a42",
  red: "#e45649",
  green: "#50a14f",
  yellow: "#986801",
  blue: "#0184bc",
  magenta: "#a626a4",
  cyan: "#0997b3",
  white: "#a0a1a7",
  brightBlack: "#4f525e",
  brightRed: "#e06c75",
  brightGreen: "#3f8f3f",
  brightYellow: "#986801",
  brightBlue: "#4078f2",
  brightMagenta: "#c678dd",
  brightCyan: "#1f9bb5",
  brightWhite: "#1b1f27",
};

function currentTheme(): ITheme {
  return document.documentElement.classList.contains("dark")
    ? DARK_THEME
    : LIGHT_THEME;
}

type Tab = { info: TerminalSessionInfo; label: string; num: number };

/**
 * 每个壳自己的编号：`PowerShell 1`、`cmd 1`……
 *
 * 新标签取**现有标签里最小的空号**，不是一路往上涨的计数器：关掉
 * PowerShell 2 再新建一个，新标签还是 PowerShell 2（用户 2026-10-27 定的）。
 * 已经在的标签不改名——否则关一个，后面几个会集体往前跳，看起来像全换了。
 */
function nextNumber(shell: TerminalShell, tabs: Tab[]): number {
  const used = new Set(
    tabs.filter((t) => t.info.shell === shell).map((t) => t.num),
  );
  let n = 1;
  while (used.has(n)) n += 1;
  return n;
}

export function TerminalView({
  process,
  active,
  chatSessionId,
  onClose,
}: {
  process: EmbeddedProcessInfo;
  active: boolean;
  /** 当前对话会话。新标签页的起点目录由它决定（项目会话 → 项目目录）。 */
  chatSessionId: string | null;
  /** 关掉最后一个标签页时关闭整个工具进程。 */
  onClose: () => Promise<void>;
}) {
  const [tabs, setTabs] = useState<Tab[]>([]);
  const [activeTab, setActiveTab] = useState<string | null>(null);
  const [shell, setShell] = useState<TerminalShell>("powershell");
  const [error, setError] = useState<string | null>(null);
  /** StrictMode 会把挂载 effect 跑两遍；这个 ref 跨两次重放保留，别开两个壳。 */
  const booted = useRef(false);
  /**
   * 下拉框里显示哪个壳 = **当前标签页的壳**。没有标签页时用 `shell`（默认
   * PowerShell，也就是上一次开的那种）。
   *
   * 用户 2026-10-27 定的交互：框里永远描述当前标签页；只有选了**不同类型**
   * 才新开一个那种标签页；「+」永远按框里的类型新建。所以这里不能存一份
   * 独立的「新标签页用哪个壳」，否则切回一个 cmd 标签时框里还写着 PowerShell。
   */
  const boxShell =
    tabs.find((t) => t.info.sessionId === activeTab)?.info.shell ?? shell;

  async function addTab(s: TerminalShell) {
    // 尺寸先给 0：后端按默认的 30×120 开，等 xterm 量出来再 resize 一次。
    // 反过来（先算尺寸再开）会让 `terminal_open` 依赖一次布局，慢且没必要。
    // 当前会话一起带过去：后端据此决定新壳站在项目目录还是工作目录。
    const info = await api.terminalOpen(
      process.processId,
      chatSessionId,
      s,
      0,
      0,
    );
    setTabs((prev) => {
      const num = nextNumber(s, prev);
      return [...prev, { info, num, label: defaultLabel(s, num) }];
    });
    setActiveTab(info.sessionId);
  }

  useEffect(() => {
    // StrictMode 里 effect 会跑两遍；第二遍再开一个标签页，用户会看到两个
    // 一模一样的 PowerShell。这个 ref 跨那两次重放保留。
    if (booted.current) return;
    booted.current = true;
    void (async () => {
      try {
        // 先挂监听再开壳：第一屏提示符是在 `terminal_open` 返回之前推过来的。
        await startTerminalBus();
        const existing = await api.terminalList(process.processId);
        if (existing.length > 0) {
          // 恢复时按后端给的开启顺序重新编号；两边各算各的计数，避免
          // PowerShell 和 cmd 抢同一个号。
          const nums: Record<TerminalShell, number> = { powershell: 0, cmd: 0 };
          const restored = existing.map((info) => {
            nums[info.shell] += 1;
            const num = nums[info.shell];
            return { info, num, label: defaultLabel(info.shell, num) };
          });
          setTabs(restored);
          setActiveTab(restored[0].info.sessionId);
          return;
        }
        await addTab("powershell");
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      }
    })();
    // 只按进程的身份重建；`addTab` 每次渲染都是新的，不进依赖表。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [process.processId]);

  /**
   * 终端里的程序用 OSC 0/2 设标题时，标签跟着变（用户 2026-12-10 要的：
   * 在里面跑 Claude，标签不该一直停在 PowerShell 1）。标题被清空、或者
   * 程序退出时，回落成「壳 + 编号」的默认名。
   *
   * 壳自己启动时也会报一次标题，内容是它自己的 exe 路径——那个不算，
   * 改成只显示壳的名字（见 `isShellSelfTitle`）。
   *
   * 标题是程序给的任意文本：换行和控制字符压成空格（否则会撑破标签），
   * 太长截断；`data-tip` 里还能看到完整的那份。
   */
  function applyTitle(sessionId: string, raw: string) {
    const clean = raw
      .replace(/[\u0000-\u001f\u007f]/g, " ")
      .replace(/\s+/g, " ")
      .trim()
      .slice(0, 120);
    setTabs((prev) => {
      let changed = false;
      const next = prev.map((t) => {
        if (t.info.sessionId !== sessionId) return t;
        const label = isShellSelfTitle(clean, t.info.shell)
          ? shellLabel(t.info.shell)
          : clean || defaultLabel(t.info.shell, t.num);
        if (label === t.label) return t;
        changed = true;
        return { ...t, label };
      });
      return changed ? next : prev;
    });
  }

  async function closeTab(sessionId: string) {
    const index = tabs.findIndex((t) => t.info.sessionId === sessionId);
    const rest = tabs.filter((t) => t.info.sessionId !== sessionId);
    forgetTerminal(sessionId);
    setTabs(rest);
    if (activeTab === sessionId) {
      const next = rest[Math.min(index, rest.length - 1)];
      setActiveTab(next ? next.info.sessionId : null);
    }
    // 最后一个标签页关掉就是关掉整个工具进程（用户 2026-12-12 定）。
    // 后端关进程会把剩下的会话一起收掉，不用再单独 `terminal_close`。
    if (rest.length === 0) {
      try {
        await onClose();
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      }
      return;
    }
    try {
      await api.terminalClose(process.processId, sessionId);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }

  // 和 `HtmlToolViewHost` / `BrowserView` 一样铺满容器：非活动时必须整块透明
  // 不可交互（不能卸载，会话还要在后台跑）。以前这里没有 `active` 处理，终端
  // 停在下面只把标签页内容 `hidden` 掉，标签条那行还留着——别的工具页面背景
  // 透明时就会透出这条标签栏（用户 2026-12-11 反馈）。
  return (
    <div
      className={`absolute inset-0 flex min-h-0 flex-col bg-canvas ${
        active ? "z-10" : "pointer-events-none z-0 opacity-0"
      }`}
      inert={!active}
      aria-hidden={!active}
    >
      {/* 工具窗口的顶部标签栏：数值和会话计划栏一致，但独立一份定义
          （`.tool-topbar`），因为它不再和计划栏落在同一个位置。 */}
      <div className="tool-topbar gap-1 px-2" data-surface="panel">
        <div className="flex min-w-0 flex-1 items-center gap-1 overflow-x-auto">
          {/* 每个标签框统一最小/最大宽度（用户 2026-12-11）：最小比默认
              PowerShell 标题框现在的宽度稍大，cmd 这种短标签也不至于窄成一条；
              最大兜住 Claude 改的长标题，超了在中间截断，完整标题看 data-tip。 */}
          {tabs.map((tab) => {
            const on = tab.info.sessionId === activeTab;
            return (
              <div
                key={tab.info.sessionId}
                className={`group flex max-w-48 min-w-28 shrink-0 items-center gap-0.5 rounded-md border px-1.5 py-0.5 ${
                  on
                    ? "border-line bg-canvas text-ink"
                    : "border-transparent text-muted hover:bg-canvas/60"
                }`}
              >
                <button
                  onClick={() => setActiveTab(tab.info.sessionId)}
                  className="min-w-0 flex-1 cursor-pointer truncate text-left text-[11px]"
                  data-tip={tab.label}
                >
                  {tab.label}
                </button>
                <button
                  onClick={() => void closeTab(tab.info.sessionId)}
                  className="flex cursor-pointer items-center justify-center rounded p-0.5 text-muted opacity-0 group-hover:opacity-100 hover:text-danger"
                  aria-label={`关闭 ${tab.label}`}
                  data-tip="关掉这个标签页"
                >
                  <XIcon className="h-3 w-3" />
                </button>
              </div>
            );
          })}
        </div>

        <button
          onClick={() => {
            void addTab(boxShell).catch((e: unknown) =>
              setError(e instanceof Error ? e.message : String(e)),
            );
          }}
          className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-accent"
          aria-label={`新建 ${shellLabel(boxShell)} 标签页`}
          data-tip={`新建 ${shellLabel(boxShell)} 标签页`}
        >
          <PlusIcon className="h-3.5 w-3.5" />
        </button>

        {/* 框里显示的是**当前标签页**的类型；选了不同的类型才新开一个那种标签页
            （选回当前类型不会触发 change，等于什么都不做）。 */}
        <select
          value={boxShell}
          onChange={(e) => {
            const next = e.target.value as TerminalShell;
            if (next === boxShell) return;
            setShell(next);
            void addTab(next).catch((err: unknown) =>
              setError(err instanceof Error ? err.message : String(err)),
            );
          }}
          className="h-5 shrink-0 cursor-pointer rounded border border-line bg-canvas px-1 text-[11px] text-muted outline-none hover:text-ink"
          data-tip="当前标签页的类型；换一个类型会新建那种标签页"
          aria-label="当前标签页的类型"
        >
          {SHELLS.map((s) => (
            <option key={s.value} value={s.value}>
              {s.label}
            </option>
          ))}
        </select>
      </div>

      {error && (
        <div className="shrink-0 border-b border-line bg-canvas px-3 py-1.5 text-[11px] text-danger">
          {error}
        </div>
      )}

      <div className="relative min-h-0 flex-1">
        {tabs.map((tab) => (
          <TerminalPane
            key={tab.info.sessionId}
            processId={process.processId}
            session={tab.info}
            visible={active && tab.info.sessionId === activeTab}
            onTitle={(title) => applyTitle(tab.info.sessionId, title)}
          />
        ))}
      </div>
    </div>
  );
}

/**
 * 一个标签页 = 一个 xterm 实例。
 *
 * 不活跃时只是 `hidden`（`display:none`），**不卸载**：滚回去还能看到之前的输出，
 * 会话也一直在后台跑。代价是隐藏期间 `fit()` 量到 0，所以尺寸统一由
 * `ResizeObserver` 在重新显示时补算，量不到就跳过。
 */
function TerminalPane({
  processId,
  session,
  visible,
  onTitle,
}: {
  processId: string;
  session: TerminalSessionInfo;
  visible: boolean;
  /** xterm 解析到 OSC 0/2 标题时回调；空串 = 标题被清掉。 */
  onTitle: (title: string) => void;
}) {
  const hostRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  /** 完整 resize（fit + 把新行列告诉 PTY）；由挂载 effect 填进来，切回标签时用。 */
  const resizeRef = useRef<() => void>(() => {});
  // 回调每次渲染都是新的；effect 只按会话建一次，用 ref 拿最新的。
  const onTitleRef = useRef(onTitle);
  onTitleRef.current = onTitle;

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    const term = new Terminal({
      fontFamily:
        '"Cascadia Code", "Cascadia Mono", Consolas, "Microsoft YaHei", monospace',
      fontSize: 13,
      lineHeight: 1.2,
      cursorBlink: true,
      scrollback: 5000,
      theme: currentTheme(),
    });
    const fit = new FitAddon();
    term.loadAddon(fit);
    term.open(host);
    termRef.current = term;

    // 中文输入法候选框的锚点。xterm 只在「这一批输出解析完光标位置变了」和
    // `compositionupdate`/每次渲染时才把隐藏 textarea 摆回硬件光标格子；Windows
    // 的 IME 在 `compositionstart` 那一刻就去量 textarea 的位置。Claude 启动和
    // 重绘的最后一帧常把硬件光标停到下方提示行末尾，这中间只要漏摆一次（重排、
    // 隐藏期间量到 0、这批输出净移动为 0），锚点就停在别处——第一下打中文时选框
    // 和拼音串整串跑到提示行末尾（用户 2026-12-10 反馈；xtermjs/xterm.js#5734，
    // Claude 只在输入行画反色假光标，硬件光标位置不是用户视线位置）。
    // 所以平时跟着光标补锚，组字期间改钉到输入行的假光标上，并在 xterm 每次
    // 重新定位之后（compositionupdate 冒泡、它的 setTimeout、onRender）钉回去：
    // - 每批输出解析完，合帧（rAF）摆一次，光标没动就不量布局；
    // - fit/重新显示之后同步摆一次（重排会挪光标行，但没有光标移动事件）；
    // - 文本框拿到焦点时摆一次；
    // - compositionstart 的捕获阶段再同步摆一次，赶在 IME 量位置前面。
    // 挂祖先是故意的：xterm 自己的监听在 textarea 上，同一目标上的监听按注册
    // 先后执行，挂 textarea 抢不到它前面；捕获阶段会先从 .xterm 上过。
    let composing = false;
    let compAnchor: { x: number; y: number } | null = null;
    let anchorFrame = 0;
    let lastAnchor = { x: -1, y: -1, cols: 0, rows: 0 };
    const placeIme = (x: number, y: number) => {
      const screen = term.element?.querySelector<HTMLElement>(".xterm-screen");
      const textarea = term.textarea;
      if (!screen || !textarea) return;
      const rect = screen.getBoundingClientRect();
      // 隐藏的标签页量出来是 0：这时候算出来的格子宽高没有意义。
      if (rect.width < 1 || rect.height < 1) return;
      const left = (Math.min(x, term.cols - 1) * rect.width) / term.cols;
      const top = (Math.min(y, term.rows - 1) * rect.height) / term.rows;
      textarea.style.left = `${left}px`;
      textarea.style.top = `${top}px`;
      // 拼音串自己的显示层跟 textarea 一起挪，否则整串还留在硬件光标那里。
      const compositionView =
        term.element?.querySelector<HTMLElement>(".composition-view");
      if (compositionView) {
        compositionView.style.left = `${left}px`;
        compositionView.style.top = `${top}px`;
      }
      lastAnchor = { x, y, cols: term.cols, rows: term.rows };
    };
    const anchorIme = () => {
      const buffer = term.buffer.active;
      // 翻在历史里时光标不在当前视口：xterm 自己也跳过，摆过去只会更错。
      const relativeY = buffer.baseY + buffer.cursorY - buffer.viewportY;
      if (relativeY < 0 || relativeY >= term.rows) return;
      // 光标格和行列都没变就不用再摆：输出高峰时不必每批都强制一次回流。
      if (
        buffer.cursorX === lastAnchor.x &&
        buffer.cursorY === lastAnchor.y &&
        term.cols === lastAnchor.cols &&
        term.rows === lastAnchor.rows
      ) {
        return;
      }
      placeIme(buffer.cursorX, buffer.cursorY);
    };
    // xterm 组字期间每次渲染和 `compositionupdate` 都会把两个层摆回硬件光标，
    // 这里在它之后重新钉到假光标格子；同时重算一次，TUI 重绘挪了行也能跟上。
    const pinComposition = () => {
      if (!composing) return;
      const cell = resolveImeCell(term);
      if (cell) compAnchor = cell;
      if (compAnchor) placeIme(compAnchor.x, compAnchor.y);
    };
    // 输出高峰时一次写会切成很多批，合到每帧最多量一次布局。
    const scheduleAnchor = () => {
      if (anchorFrame !== 0) return;
      anchorFrame = requestAnimationFrame(() => {
        anchorFrame = 0;
        if (!composing) anchorIme();
      });
    };
    const onCompositionStart = () => {
      composing = true;
      compAnchor = resolveImeCell(term);
      if (compAnchor) placeIme(compAnchor.x, compAnchor.y);
    };
    // xterm 的 compositionupdate 监听挂在 textarea 上（冒泡），祖上的冒泡监听
    // 后在它之后执行，正好把位置抢回来；宿主可能再异步量一次，补一帧。
    const onCompositionUpdate = () => {
      pinComposition();
      setTimeout(pinComposition, 0);
    };
    const onCompositionEnd = () => {
      composing = false;
      compAnchor = null;
      // 组字期间 lastAnchor 记的是假光标格子，下一批输出要重新按硬件光标摆。
      lastAnchor = { x: -1, y: -1, cols: 0, rows: 0 };
    };
    term.element?.addEventListener("compositionstart", onCompositionStart, true);
    term.element?.addEventListener("compositionupdate", onCompositionUpdate);
    term.element?.addEventListener("compositionend", onCompositionEnd, true);
    term.textarea?.addEventListener("focus", anchorIme);
    // 注册顺序有讲究：xterm 在 open 时先注册了自己的 onRender，我们后注册，
    // 每次渲染就排在它后面跑（它刚把位置摆回硬件光标）。它还会在本次渲染后
    // 用 setTimeout 再摆一次，所以我们也排一个定时器，跑在它后面。
    const renderPin = term.onRender(() => {
      if (!composing) return;
      pinComposition();
      setTimeout(pinComposition, 0);
    });
    const writeParsed = term.onWriteParsed(() => {
      if (!composing) scheduleAnchor();
    });

    // 复制/粘贴交给浏览器自己的 copy/paste 事件。xterm 默认把 Ctrl+C / Ctrl+V
    // 当控制字节直接写进 PTY 并 preventDefault，原生的复制/粘贴事件根本不会
    // 发生（用户 2026-12-10 反馈两样都失效）。这里只对这几个组合返回 false，
    // 让 xterm 提前放行；xterm 自己在 .xterm 元素上挂了 copy/paste 监听，会按
    // 终端语义取选区、走 bracketed paste。没选中时 Ctrl+C 仍照常送 ^C。
    term.attachCustomKeyEventHandler((e) => {
      if (e.type !== "keydown") return true;
      // AltGr 在 Windows 上表现为 Ctrl+Alt，别把替代字符的输入当快捷键。
      if (e.altKey) return true;
      const key = e.key.toLowerCase();
      if (e.ctrlKey && !e.shiftKey && key === "c") {
        // 有选区才是「复制」；没有选区继续当中断/退出用。
        return !term.hasSelection();
      }
      if (e.ctrlKey && e.shiftKey && key === "c") return false;
      if (e.ctrlKey && key === "v") return false;
      if (e.ctrlKey && e.key === "Insert") return false;
      if (e.shiftKey && e.key === "Insert") return false;
      return true;
    });

    const resize = () => {
      // 隐藏的标签页量出来是 0：这时候 fit 会把行列算成负数，别碰它。
      if (host.clientWidth < 10 || host.clientHeight < 10) return;
      try {
        fit.fit();
      } catch {
        return;
      }
      // 重排可能把光标行挪了，但没有光标移动事件——锚点在这里补。
      anchorIme();
      void api
        .terminalResize(processId, session.sessionId, term.rows, term.cols)
        .catch(() => {});
    };
    resize();
    resizeRef.current = resize;

    const detach = attachTerminal(session.sessionId, {
      data: (bytes) => term.write(bytes),
      exit: (code) => {
        // 壳本身退出了：标题没有意义了，标签回到默认名。
        onTitleRef.current("");
        term.write(
          `\r\n\x1b[90m[进程已退出${
            code === null ? "" : `，退出码 ${code}`
          }]\x1b[0m\r\n`,
        );
      },
    });

    // OSC 0 / OSC 2（`ESC ] 0;标题 BEL`）由 xterm 解析后从这里出来。
    // 程序把标题改回去或清空时，标签也跟着回。
    const titleListener = term.onTitleChange((title) => {
      onTitleRef.current(title);
    });

    const input = term.onData((data) => {
      void api
        .terminalWrite(processId, session.sessionId, encodeBase64(data))
        .catch(() => {});
    });

    const observer = new ResizeObserver(resize);
    observer.observe(host);

    // 主题是挂在 <html> 的 class 上的（见 index.css），跟着它换。
    const repaint = () => {
      term.options.theme = currentTheme();
    };
    const themeObserver = new MutationObserver(repaint);
    themeObserver.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["class"],
    });

    return () => {
      detach();
      titleListener.dispose();
      writeParsed.dispose();
      renderPin.dispose();
      input.dispose();
      cancelAnimationFrame(anchorFrame);
      observer.disconnect();
      themeObserver.disconnect();
      term.element?.removeEventListener("compositionstart", onCompositionStart, true);
      term.element?.removeEventListener("compositionupdate", onCompositionUpdate);
      term.element?.removeEventListener("compositionend", onCompositionEnd, true);
      term.textarea?.removeEventListener("focus", anchorIme);
      term.dispose();
      termRef.current = null;
      resizeRef.current = () => {};
    };
  }, [processId, session.sessionId]);

  // 切回来时补一次尺寸、把焦点还给终端——不然用户得先点一下才能打字。
  // 尺寸走挂载 effect 里那套完整的 resize：只 `fit()` 的话 xterm 重排了、
  // ConPTY 还按旧行列排，Claude 的相对定位会落在错行；锚点也跟着错。
  // 隐藏期间量到 0 时 resize 自己会跳过，留给 ResizeObserver。
  useEffect(() => {
    if (!visible) return;
    const id = requestAnimationFrame(() => {
      resizeRef.current();
      termRef.current?.focus();
    });
    return () => cancelAnimationFrame(id);
  }, [visible]);

  // `overflow-clip` 不是装饰：中文输入法组合时，xterm 的 textarea / 预编辑层
  // 会往右伸出终端边界；浏览器为了把聚焦元素滚进视野，会去滚最近的 overflow
  // 祖先（<main> 虽然是 overflow-hidden，照样能被 scrollIntoView 带着滚），
  // 结果整个工具面板被往左挤（用户 2026-12-10 反馈）。在这里直接裁掉，
  // 溢出就到不了祖先。
  return (
    <div
      ref={hostRef}
      className={`absolute inset-0 overflow-clip p-2 ${visible ? "" : "hidden"}`}
    />
  );
}
