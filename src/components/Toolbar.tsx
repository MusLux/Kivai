import { useEffect, useState, type MouseEvent as ReactMouseEvent } from "react";
import type { EmbeddedProcessInfo } from "../types";
import { ExtensionGlyph } from "./ExtensionGlyph";
import { PopMenu, PopMenuItem } from "./PopMenu";
import {
  ExtensionsIcon,
  GearIcon,
  MemoryIcon,
  PackageIcon,
  ProjectSessionsIcon,
  SkillsIcon,
  SubagentsIcon,
  XIcon,
} from "./icons";

/**
 * 左侧常驻工具栏（44px）。
 *
 * 以前这是侧边栏收起后的图标条，展开侧边栏就整条消失；现在它**永远在**，
 * 侧边栏是在它右边另开的一栏（用户 2026-11-12 定的）。所以这里不放品牌
 * 和新会话——那些跟着侧边栏走；工具栏只保留「打开侧边栏」、内嵌工具进程，
 * 以及产出/记忆/扩展/设置四个固定入口。
 *
 * 以后新增的功能图标也加在这条上。
 *
 * 模块按钮（项目与会话 / 技能 / 子 Agent）点一下就是「回这个模块的落点」，
 * 不再兼做收起左栏（用户 2026-12-11 定）：收起走左栏自己的按钮，左栏收着
 * 时点模块会先把它展开。
 */
export function Toolbar({
  deepEnabled,
  sessionOpen,
  onOpenSession,
  agentsAvailable,
  agentsOpen,
  onOpenAgents,
  skillsAvailable,
  skillsOpen,
  onOpenSkills,
  processes,
  activeToolId,
  onSelectProcess,
  onCloseProcess,
  onOpenOutputs,
  onOpenMemory,
  onOpenExtensions,
  onOpenSettings,
  extensionsAvailable,
  memoryOpen,
  outputsOpen,
  extensionsOpen,
  settingsOpen,
}: {
  /** 深度AI 总开关：关着时侧边栏里没有项目区，提示词也跟着只念「会话」。 */
  deepEnabled: boolean;
  /** 左栏现在显示的是项目/会话列表（会话模块是当前模块）。 */
  sessionOpen: boolean;
  /** 点会话模块：回到会话落点；左栏收着时顺便展开。 */
  onOpenSession: () => void;
  /** 深度AI 开着：子 Agent 入口才成立（定义是全局的，不要求先选中项目）。 */
  agentsAvailable: boolean;
  /** 左栏现在显示的是子 Agent 列表。 */
  agentsOpen: boolean;
  onOpenAgents: () => void;
  /** 深度AI 开着：技能管理器才成立（技能索引只在深度那一轮进提示词）。 */
  skillsAvailable: boolean;
  /** 左栏现在显示的是技能列表。 */
  skillsOpen: boolean;
  onOpenSkills: () => void;
  /** 主窗口里正在运行的内嵌工具进程。独立窗口工具不在这里。 */
  processes: EmbeddedProcessInfo[];
  /** 当前主区域显示哪个内嵌进程；`null` = 对话。 */
  activeToolId: string | null;
  onSelectProcess: (processId: string) => void;
  /** 关闭一个内嵌工具进程（右键图标弹出的「关闭工具」走这里）。 */
  onCloseProcess: (processId: string) => void;
  onOpenOutputs: () => void;
  onOpenMemory: () => void;
  onOpenExtensions: () => void;
  onOpenSettings: () => void;
  extensionsAvailable: boolean;
  memoryOpen: boolean;
  outputsOpen: boolean;
  extensionsOpen: boolean;
  settingsOpen: boolean;
}) {
  // 进程超过 4 个时，`+N` 在工具栏右边弹出完整列表。以前这个入口是把侧栏
  // 展开去「工具区」看，现在工具区没了，浮层就是唯一的去处。
  const [moreOpen, setMoreOpen] = useState(false);

  /**
   * 右键工具进程图标弹出的「关闭工具」浮窗（用户 2026-12-12 定）。
   * 坐标是视口坐标，浮窗用 `fixed` 跟着鼠标出现；点别处、Esc、滚轮都收起。
   * 这是终端/浏览器之外的通用关闭入口，也是所有工具进程的兜底入口。
   */
  const [ctxMenu, setCtxMenu] = useState<{
    processId: string;
    name: string;
    x: number;
    y: number;
  } | null>(null);

  useEffect(() => {
    if (!ctxMenu) return;
    function dismiss(e: Event) {
      // 菜单内部的 mousedown 交给菜单自己的按钮处理，这里只收外面的。
      if (
        e.target instanceof Element &&
        e.target.closest(".tool-ctx-menu")
      ) {
        return;
      }
      setCtxMenu(null);
    }
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape") setCtxMenu(null);
    }
    window.addEventListener("mousedown", dismiss);
    window.addEventListener("resize", dismiss);
    window.addEventListener("wheel", dismiss, true);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", dismiss);
      window.removeEventListener("resize", dismiss);
      window.removeEventListener("wheel", dismiss, true);
      window.removeEventListener("keydown", onKey);
    };
  }, [ctxMenu]);

  /** 右键一个工具进程图标：停掉浏览器默认菜单，弹出「关闭工具」。 */
  function openProcessMenu(e: ReactMouseEvent, p: EmbeddedProcessInfo) {
    e.preventDefault();
    setMoreOpen(false);
    setCtxMenu({
      processId: p.processId,
      name: p.title || p.name,
      x: e.clientX,
      y: e.clientY,
    });
  }

  const btn = "flex h-7 w-7 cursor-pointer items-center justify-center rounded-md";
  // 选中和悬停只换底色，字色/图标色始终是正文色（用户 2026-10-29）。
  // 悬停底色和选中一致（用户 2026-11-12）：移入图标就该和点下去一样。
  const idle = "text-ink hover:bg-selected";
  const on = "bg-selected text-ink";

  const sidebarTip = deepEnabled ? "项目与会话" : "会话";

  return (
    <div
      className="relative z-20 flex w-11 shrink-0 flex-col items-center bg-chrome py-3"
      data-surface="chrome"
    >
      <button
        onClick={onOpenSession}
        className={`${btn} ${sessionOpen ? on : idle}`}
        data-tip={sidebarTip}
        aria-label={sidebarTip}
        aria-expanded={sessionOpen}
      >
        <ProjectSessionsIcon className="h-4 w-4" />
      </button>

      {/* 技能：只看深度AI 开关。左栏列出项目 + 全局技能，选中之后主区域换成
          编辑器。位置在子 Agent 上面（用户 2026-11-16 定的）。 */}
      {skillsAvailable && (
        <button
          onClick={onOpenSkills}
          className={`${btn} mt-1 ${skillsOpen ? on : idle}`}
          data-tip="技能"
          aria-label="技能"
          aria-expanded={skillsOpen}
        >
          <SkillsIcon className="h-4 w-4" />
        </button>
      )}

      {/* 子 Agent：只看深度AI 开关。定义是全局的，不要求先选中项目；
          点开之后左栏换成全部子 Agent 列表，每条写着它应用到哪些项目。 */}
      {agentsAvailable && (
        <button
          onClick={onOpenAgents}
          className={`${btn} mt-1 ${agentsOpen ? on : idle}`}
          data-tip="子 Agent"
          aria-label="子 Agent"
          aria-expanded={agentsOpen}
        >
          <SubagentsIcon className="h-4 w-4" />
        </button>
      )}

      {/* 内嵌工具进程：最多摆 4 个，再多点 `+N` 弹出完整列表。 */}
      {processes.length > 0 && (
        <div className="mt-2 flex flex-col items-center gap-1 border-t border-line/50 pt-2">
          {processes.slice(0, 4).map((p) => {
            const active = p.processId === activeToolId;
            return (
              <button
                key={p.processId}
                onClick={() => onSelectProcess(p.processId)}
                onContextMenu={(e) => openProcessMenu(e, p)}
                className={`${btn} ${active ? on : idle}`}
                data-tip={`${p.title || p.name}\n内嵌工具进程`}
                aria-label={p.title || p.name}
                aria-haspopup="menu"
              >
                <ExtensionGlyph
                  icon={p.iconDataUrl}
                  kind="tool"
                  className="h-4 w-4"
                />
              </button>
            );
          })}
          {processes.length > 4 && (
            <div className="relative">
              <button
                onClick={() => setMoreOpen((v) => !v)}
                className={`${btn} ${idle} font-mono text-[11px]`}
                data-tip={`还有 ${processes.length - 4} 个工具进程`}
                aria-label={`还有 ${processes.length - 4} 个工具进程`}
                aria-expanded={moreOpen}
                aria-haspopup="menu"
              >
                +{processes.length - 4}
              </button>
              {moreOpen && (
                <PopMenu
                  label="工具进程"
                  onClose={() => setMoreOpen(false)}
                  className="absolute left-full top-0 z-40 ml-1 w-52"
                >
                  {processes.map((p) => (
                    <PopMenuItem
                      key={p.processId}
                      icon={
                        <ExtensionGlyph
                          icon={p.iconDataUrl}
                          kind="tool"
                          className="h-3.5 w-3.5"
                        />
                      }
                      checked={p.processId === activeToolId}
                      onClick={() => {
                        setMoreOpen(false);
                        onSelectProcess(p.processId);
                      }}
                      onContextMenu={(e) => openProcessMenu(e, p)}
                    >
                      {p.title || p.name}
                    </PopMenuItem>
                  ))}
                </PopMenu>
              )}
            </div>
          )}
        </div>
      )}

      {/* 固定入口。侧边栏里不再重复这四个按钮（用户 2026-11-12 定的）。 */}
      <div className="mt-auto flex flex-col items-center gap-1">
        <button
          onClick={onOpenOutputs}
          className={`${btn} ${outputsOpen ? on : idle}`}
          data-tip="产出"
          aria-label="产出"
        >
          <PackageIcon className="h-4 w-4" />
        </button>
        <button
          onClick={onOpenMemory}
          className={`${btn} ${memoryOpen ? on : idle}`}
          data-tip="记忆"
          aria-label="记忆"
        >
          <MemoryIcon className="h-4 w-4" />
        </button>
        {extensionsAvailable && (
          <button
            onClick={onOpenExtensions}
            className={`${btn} ${extensionsOpen ? on : idle}`}
            data-tip="扩展"
            aria-label="扩展"
          >
            <ExtensionsIcon className="h-4 w-4" />
          </button>
        )}
        <button
          onClick={onOpenSettings}
          className={`${btn} ${settingsOpen ? on : idle}`}
          data-tip="设置"
          aria-label="设置"
        >
          <GearIcon className="h-4 w-4" />
        </button>
      </div>

      {/* 右键工具进程图标弹出的「关闭工具」。贴边时往上收一点，别出视口。 */}
      {ctxMenu && (
        <PopMenu
          label="工具进程操作"
          onClose={() => setCtxMenu(null)}
          className="tool-ctx-menu fixed z-50 w-36"
          style={{
            left: ctxMenu.x,
            top: Math.min(ctxMenu.y, window.innerHeight - 52),
          }}
        >
          <PopMenuItem
            danger
            icon={<XIcon className="h-3.5 w-3.5" />}
            title={`关闭「${ctxMenu.name}」`}
            onClick={() => {
              const id = ctxMenu.processId;
              setCtxMenu(null);
              onCloseProcess(id);
            }}
          >
            关闭工具
          </PopMenuItem>
        </PopMenu>
      )}
    </div>
  );
}
