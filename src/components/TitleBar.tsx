import { Fragment, useEffect, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { api } from "../lib/ipc";
import type { ExtensionInfo, ExtensionList, TitlebarNode } from "../types";
import { ExtensionGlyph } from "./ExtensionGlyph";
import {
  ArrowLeftIcon,
  ArrowRightIcon,
  BookIcon,
  ChevronDown,
  ChevronRight,
  ExtensionsIcon,
  GearIcon,
  InfoIcon,
  MaximizeIcon,
  MessageIcon,
  MinimizeIcon,
  MoreVerticalIcon,
  PowerIcon,
  RefreshIcon,
  RestoreIcon,
  TitlebarManageIcon,
  XIcon,
} from "./icons";

/**
 * 自绘标题栏（窗口是 `decorations: false`）。
 *
 * 系统标题栏那枚默认图标和「Kivai（开元）」文字都不要了（用户 2026-10-22
 * 定的）。侧边栏开关已经移到左侧常驻工具栏（用户 2026-11-12 定的），这里
 * 左边是上一/下一视图、帮助、关于，因此内容整体向左靠。
 *
 * 帮助、关于紧挨着左缘。深度AI 开着时，两者之间多一枚竖着的「···」：
 * 「管理组件」入口在那里。标题栏里放的全是**引用**；
 * 工具和插件本体的管理在右侧扩展面板。
 *
 * 标题栏里的模块是加进来那一刻的快照：之后在「管理组件」里增删工具、改模块名，
 * 都不回写扩展面板的模块和工具。菜单也只画快照里显式存在的工具引用。
 *
 * 根节点可以是组件、模块或工具。组件只是可选的分组；模块/工具直接加到
 * 根上时，本身就占一个组件的位置——模块展开成工具菜单，工具点一下直接开窗。
 * 每个菜单项都是标题栏引用，只画工具（`kind === "tool"`）——插件在编辑器里
 * 根本不出现，后端也会再拒一次。
 */
export function TitleBar({
  canGoBack,
  canGoForward,
  onGoBack,
  onGoForward,
  onOpenDocs,
  onOpenFeedback,
  onOpenSettings,
  onOpenAbout,
  onCheckUpdate,
  extensionEnabled,
  titlebar,
  extensions,
  onOpenExtensions,
  onOpenTool,
  onManageTitlebar,
}: {
  /** 主区域历史里还有没有上一条 / 下一条可去的视图。 */
  canGoBack: boolean;
  canGoForward: boolean;
  onGoBack: () => void;
  onGoForward: () => void;
  /** 「操作文档」：用浏览器工具打开随包说明书。 */
  onOpenDocs: () => void;
  /** 「意见反馈」：打开反馈对话框（复制反馈内容，不自动发送）。 */
  onOpenFeedback: () => void;
  onOpenSettings: () => void;
  onOpenAbout: () => void;
  /** 「检查更新…」。目前没有更新源，由 App 给出说明。 */
  onCheckUpdate: () => void;
  /** 深度AI 总开关。关着时整块扩展入口都不画。 */
  extensionEnabled: boolean;
  /** 标题栏引用树。根节点是组件；只读，改它去「···」里的管理组件。 */
  titlebar: TitlebarNode[];
  /** 当前会话看得到的扩展。标题栏上的工具从这里取名字和图标。 */
  extensions: ExtensionList | null;
  onOpenExtensions: () => void;
  /** 点标题栏里的一个工具：打开/聚焦它的窗口。 */
  onOpenTool: (id: string) => void;
  /** 「···」菜单：打开「管理组件」。 */
  onManageTitlebar: () => void;
}) {
  const [openMenu, setOpenMenu] = useState<string | null>(null);
  /**
   * 组件菜单里正展开的模块子菜单（模块节点 id）。鼠标移到模块行上时开，
   * 换到别的行就换；菜单本身一关就清空，免得下次打开时还留着。
   */
  const [openSub, setOpenSub] = useState<string | null>(null);
  /** 子菜单往左翻：组件菜单离窗口右缘太近时，右侧塞不下。 */
  const [subFlip, setSubFlip] = useState(false);
  const [maximized, setMaximized] = useState(false);
  /**
   * 扩展面板拖着一个工具、指针落在标题栏上时的插入位置（第几个根节点之前）。
   * `null` = 指针不在标题栏上。拖拽本身由扩展面板的 pointer 事件驱动，
   * 这里只负责画出插入标记；真正加引用由 App 在松手时做。
   */
  const [dropAt, setDropAt] = useState<number | null>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  /** 鼠标离开菜单区域后延时收起；斜着移向下拉项时不会被中途的空隙误关。 */
  const closeTimer = useRef<number | null>(null);

  function cancelMenuClose() {
    if (closeTimer.current !== null) {
      window.clearTimeout(closeTimer.current);
      closeTimer.current = null;
    }
  }

  function scheduleMenuClose() {
    if (!openMenu || closeTimer.current !== null) return;
    closeTimer.current = window.setTimeout(() => {
      closeTimer.current = null;
      setOpenMenu(null);
    }, 150);
  }

  useEffect(() => cancelMenuClose, []);

  // 换菜单、关菜单时都把模块子菜单收掉。
  useEffect(() => {
    setOpenSub(null);
    setSubFlip(false);
  }, [openMenu]);

  // 扩展面板的指针拖拽每次移动都会广播落点。Tauri 开着原生拖放（Composer 的
  // 文件拖入靠它），HTML5 的拖拽事件在 Windows 上收不到，所以走这条自定义事件。
  useEffect(() => {
    function onDrop(e: Event) {
      const detail = (e as CustomEvent<unknown>).detail;
      setDropAt(typeof detail === "number" ? detail : null);
    }
    window.addEventListener("kivai:titlebar-drop", onDrop);
    return () => window.removeEventListener("kivai:titlebar-drop", onDrop);
  }, []);

  // 点菜单外面、或者按 Esc 收起。菜单本身不参与 App 那套「一次关一层」的
  // Esc 链（它不算对话框），所以自己管。
  useEffect(() => {
    if (!openMenu) return;
    function onDown(e: MouseEvent) {
      if (menuRef.current?.contains(e.target as Node)) return;
      setOpenMenu(null);
    }
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape") setOpenMenu(null);
    }
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [openMenu]);

  // 最大化状态决定第二个窗口按钮画「最大化」还是「还原」。双击拖拽区也能
  // 最大化（Tauri 的 drag region 自带），那条路不经过这里的按钮，所以监听
  // 窗口尺寸变化重新问一遍。
  useEffect(() => {
    let win: ReturnType<typeof getCurrentWindow>;
    try {
      win = getCurrentWindow();
    } catch {
      // 浏览器里跑 vite dev 时没有 Tauri 全局对象；窗口按钮本来也不该工作。
      return;
    }
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const sync = () => {
      void win
        .isMaximized()
        .then((v) => {
          if (!disposed) setMaximized(v);
        })
        .catch(() => {
          /* 读不到就按未最大化显示 */
        });
    };
    sync();
    void win
      .onResized(sync)
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {
        /* 监听不上就只靠点击时更新 */
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  async function minimize() {
    try {
      await getCurrentWindow().minimize();
    } catch {
      /* 窗口 API 失败不值得打断用户 */
    }
  }

  async function toggleMaximize() {
    try {
      const win = getCurrentWindow();
      await win.toggleMaximize();
      setMaximized(await win.isMaximized());
    } catch {
      /* 同上 */
    }
  }

  async function hideToTray() {
    try {
      // 这里只管「请求关闭」；后端在 `CloseRequested` 里把它改成隐藏窗口。
      // 不要在这里判断或直接 hide，否则绕过窗口状态插件和统一的那一处逻辑。
      await getCurrentWindow().close();
    } catch {
      /* 同上 */
    }
  }

  async function quit() {
    try {
      // **真正的退出**走一条专门的命令。窗口的 ❌ 只是藏到托盘（后端在
      // `CloseRequested` 里拦下来），这里再调 `close()` 只会把窗口藏起来。
      await api.quitApp();
    } catch {
      /* 同上 */
    }
  }

  /** 点菜单项：先收菜单，再做事。 */
  function run(fn: () => void) {
    return () => {
      setOpenMenu(null);
      fn();
    };
  }

  // 根节点可以是组件、模块或工具：后两者直接放上标题栏时，本身就当一个组件用。
  // 插件节点即使被手改进了库（后端会拒，但库是用户能碰的）也不会被画出来。
  const roots = titlebar
    .filter(
      (n) =>
        n.parentId === null &&
        (n.kind === "component" || n.kind === "module" || n.kind === "tool"),
    )
    .sort((a, b) => a.sort - b.sort);
  const childrenOf = (parentId: string) =>
    titlebar
      .filter((n) => n.parentId === parentId)
      .sort((a, b) => a.sort - b.sort);

  const toolById = new Map<string, ExtensionInfo>();
  for (const p of extensions?.packages ?? []) {
    if (p.kind === "tool") toolById.set(p.id, p);
  }
  /** 工具的名字跟扩展包走；包暂时看不到时退回加节点时记下的名字。 */
  function toolName(node: TitlebarNode): string {
    return toolById.get(node.refId)?.name ?? node.label;
  }
  /** 下拉菜单里的工具行：图标和名字一起画。 */
  function toolMenuIcon(node: TitlebarNode) {
    return (
      <ExtensionGlyph
        icon={toolById.get(node.refId)?.iconDataUrl ?? null}
        kind="tool"
        className="h-3.5 w-3.5"
      />
    );
  }

  /** 根上的模块：菜单里只列标题栏快照自己的工具引用。 */
  function moduleBody(module: TitlebarNode) {
    const tools = childrenOf(module.id).filter((t) => t.kind === "tool");
    return (
      <MenuPanel>
        {tools.length === 0 ? (
          <div className="px-3 py-1.5 text-[11.5px] leading-relaxed text-muted">
            这个模块里还没有工具引用。
          </div>
        ) : (
          tools.map((tool) => (
            <MenuItem
              key={tool.id}
              icon={toolMenuIcon(tool)}
              onClick={run(() => onOpenTool(tool.refId))}
              title={`打开「${toolName(tool)}」`}
            >
              <span className="truncate">{toolName(tool)}</span>
            </MenuItem>
          ))
        )}
      </MenuPanel>
    );
  }

  /** 子菜单宽度（和其他标题栏菜单一致），给翻边判断用。 */
  const SUB_W = 200;

  /** 鼠标进入模块行：展开该模块的子菜单，并判断往右还是往左弹。 */
  function showSubmenu(id: string, el: HTMLElement) {
    setOpenSub(id);
    const rect = el.getBoundingClientRect();
    setSubFlip(rect.right + SUB_W + 8 > window.innerWidth);
  }

  /** 点模块行：展开/收起。悬停已经能开，点击是给触控和键盘留的路。 */
  function toggleSubmenu(id: string, el: HTMLElement) {
    if (openSub === id) {
      setOpenSub(null);
      return;
    }
    showSubmenu(id, el);
  }

  function menuBody(component: TitlebarNode) {
    const children = childrenOf(component.id);
    return (
      <MenuPanel overhang onMouseLeave={() => setOpenSub(null)}>
        {children.length === 0 ? (
          <div className="px-3 py-1.5 text-[11.5px] leading-relaxed text-muted">
            空组件。去「···」菜单的「管理组件」里加模块或工具。
          </div>
        ) : (
          children.map((node) => {
            if (node.kind === "module") {
              // 标题栏里的模块是一份独立快照：只画这里显式加的引用，
              // 不再按扩展面板的模块归属自动补成员。两边互不影响。
              // 模块单独占一行，工具收在右侧子菜单里（用户 2026-10-31 定的）。
              const tools = childrenOf(node.id).filter((t) => t.kind === "tool");
              const open = openSub === node.id;
              return (
                <div key={node.id} className="relative">
                  <button
                    onClick={(e) => toggleSubmenu(node.id, e.currentTarget)}
                    onMouseEnter={(e) => showSubmenu(node.id, e.currentTarget)}
                    aria-haspopup="menu"
                    aria-expanded={open}
                    className={`flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-[12px] text-ink ${
                      open ? "bg-hover" : "hover:bg-hover"
                    }`}
                  >
                    <span className="min-w-0 flex-1 truncate">{node.label}</span>
                    <ChevronRight className="h-3 w-3 shrink-0 text-muted" />
                  </button>
                  {open && (
                    <div
                      className={`menu-pop absolute top-0 z-50 w-[200px] rounded-md border border-line bg-canvas py-1 shadow-lg ${
                        // 行顶对齐；右边放不下就翻到组件菜单左侧。
                        subFlip ? "right-full" : "left-full"
                      }`}
                    >
                      {tools.length === 0 ? (
                        <div className="px-3 py-1.5 text-[11.5px] leading-relaxed text-muted">
                          这个模块里还没有工具引用。
                        </div>
                      ) : (
                        tools.map((tool) => (
                          <MenuItem
                            key={tool.id}
                            icon={toolMenuIcon(tool)}
                            onClick={run(() => onOpenTool(tool.refId))}
                            title={`打开「${toolName(tool)}」`}
                          >
                            <span className="truncate">{toolName(tool)}</span>
                          </MenuItem>
                        ))
                      )}
                    </div>
                  )}
                </div>
              );
            }
            if (node.kind !== "tool") return null;
            return (
              <MenuItem
                key={node.id}
                icon={toolMenuIcon(node)}
                onClick={run(() => onOpenTool(node.refId))}
                onMouseEnter={() => setOpenSub(null)}
                title={`打开「${toolName(node)}」`}
              >
                <span className="truncate">{toolName(node)}</span>
              </MenuItem>
            );
          })
        )}
      </MenuPanel>
    );
  }

  // 悬停色**不要**写进公共类：关闭按钮的红色要和这里的悬停底色
  // 抢同一个属性，Tailwind 按生成顺序而不是类名顺序决定谁赢，结果就是
  // 图标变白了、红底却没上，看起来像「鼠标一放上去 X 就消失」。三种状态
  // 各给各的，公共类只留不会打架的布局和默认色。
  //
  // 文字和图标一律用正文色（用户 2026-10-29：标题栏要更深），悬停/按下
  // 只换底色、不改字色；悬停直接上选中色（用户 2026-11-12：移入和点下去
  // 要一样），按下不再另加深一档。
  const winBtn =
    "flex h-full w-[46px] cursor-pointer items-center justify-center text-ink";
  const winBtnHover = "hover:bg-selected";

  return (
    <div
      data-tauri-drag-region
      data-kivai-titlebar
      className="relative z-30 flex h-9 shrink-0 items-center bg-chrome"
      data-surface="chrome"
    >
      {/* 最左边是上一/下一视图，然后才是帮助、关于（侧栏开关已于 2026-11-12
          移到工具栏），窗口按钮仍在最右。深度AI 开着时还有一枚竖着的「···」——
          标题栏的添加/编辑全在它下面，不再单独放扩展图标；它排在用户自加的
          组件/模块/工具后面（2026-10-31）。 */}
      <div ref={menuRef} className="flex h-full shrink-0 items-center gap-0.5">
        {/* 上一/下一视图：翻主区域（对话 ↔ 工具）的访问历史。放在帮助前面，
            和后面的文字菜单之间不再加竖线（用户 2026-11-12 去掉）。 */}
        <div className="flex shrink-0 items-center gap-0.5 pl-1.5">
          <ViewNavButton
            label="上一视图"
            disabled={!canGoBack}
            onClick={() => {
              setOpenMenu(null);
              onGoBack();
            }}
          >
            <ArrowLeftIcon className="h-4 w-4" />
          </ViewNavButton>
          <ViewNavButton
            label="下一视图"
            disabled={!canGoForward}
            onClick={() => {
              setOpenMenu(null);
              onGoForward();
            }}
          >
            <ArrowRightIcon className="h-4 w-4" />
          </ViewNavButton>
        </div>

        <MenuButton
          label="帮助"
          open={openMenu === "help"}
          onClick={() => setOpenMenu(openMenu === "help" ? null : "help")}
          onMouseEnter={cancelMenuClose}
          onMouseLeave={scheduleMenuClose}
        >
          <MenuPanel>
            <MenuItem icon={<BookIcon />} onClick={run(onOpenDocs)}>
              操作文档
            </MenuItem>
            <MenuItem icon={<MessageIcon />} onClick={run(onOpenFeedback)}>
              意见反馈
            </MenuItem>
            <MenuDivider />
            <MenuItem icon={<GearIcon />} onClick={run(onOpenSettings)}>
              设置
            </MenuItem>
          </MenuPanel>
        </MenuButton>

        <MenuButton
          label="关于"
          open={openMenu === "about"}
          onClick={() => setOpenMenu(openMenu === "about" ? null : "about")}
          onMouseEnter={cancelMenuClose}
          onMouseLeave={scheduleMenuClose}
        >
          <MenuPanel>
            <MenuItem icon={<InfoIcon />} onClick={run(onOpenAbout)}>
              关于 Kivai
            </MenuItem>
            <MenuItem icon={<RefreshIcon />} onClick={run(onCheckUpdate)}>
              检查更新…
            </MenuItem>
            <MenuDivider />
            <MenuItem icon={<PowerIcon />} onClick={run(() => void quit())}>
              退出 Kivai
            </MenuItem>
          </MenuPanel>
        </MenuButton>

        {/* 组件菜单跟着标题栏引用树长；这里**不渲染插件**，也不给「加插件」
            的地方。加引用/改名/排序都去「···」里的「管理组件」。
            拖模块/工具过来时，只在两个根节点之间画一根插入标记：引用只能作为
            新的根落到标题栏这一层，不能塞进组件/模块里面（用户 2026-10-26 定的）。 */}
        {extensionEnabled && (roots.length > 0 || dropAt !== null) && (
          <>
            {roots.length > 0 && <div className="mx-1 h-4 w-px shrink-0 bg-line" />}
            {roots.map((node, i) => {
              const key = `ext:${node.id}`;
              // 根上的工具没有子菜单，点一下就是打开窗口。标题栏上只画图标，
              // 名字放在悬停提示里（用户 2026-10-26 定的）。
              if (node.kind === "tool") {
                const name = toolName(node);
                return (
                  <Fragment key={key}>
                    {dropAt === i && <InsertMarker />}
                    <button
                      data-titlebar-root
                      onClick={() => onOpenTool(node.refId)}
                      className="flex h-full w-9 shrink-0 cursor-pointer items-center justify-center text-ink hover:bg-selected"
                      data-tip={name}
                      aria-label={name}
                    >
                      <ExtensionGlyph
                        icon={toolById.get(node.refId)?.iconDataUrl ?? null}
                        kind="tool"
                      />
                    </button>
                  </Fragment>
                );
              }
              return (
                <Fragment key={key}>
                  {dropAt === i && <InsertMarker />}
                  <div data-titlebar-root className="h-full">
                    <MenuButton
                      label={node.label}
                      // 用户自己加到标题栏的组件/模块不画右侧下箭头（用户 2026-10-31 定的）；
                      // 「帮助」「关于」是固定菜单，保留。
                      chevron={false}
                      open={openMenu === key}
                      onClick={() => setOpenMenu(openMenu === key ? null : key)}
                      onMouseEnter={cancelMenuClose}
                      onMouseLeave={scheduleMenuClose}
                    >
                      {node.kind === "component" ? menuBody(node) : moduleBody(node)}
                    </MenuButton>
                  </div>
                </Fragment>
              );
            })}
            {dropAt === roots.length && <InsertMarker />}
          </>
        )}

        {/* 「···」永远排在用户自己加的组件/模块/工具后面（用户 2026-10-31 定的），
            这样扩展引用长了也不会把它推到中间去。 */}
        {extensionEnabled && (
          <MenuButton
            icon={<MoreVerticalIcon className="h-4 w-4" />}
            ariaLabel="标题栏菜单"
            open={openMenu === "titlebar"}
            onClick={() =>
              setOpenMenu(openMenu === "titlebar" ? null : "titlebar")
            }
            onMouseEnter={cancelMenuClose}
            onMouseLeave={scheduleMenuClose}
          >
            <MenuPanel>
              <MenuItem
                icon={<TitlebarManageIcon />}
                onClick={run(onManageTitlebar)}
              >
                管理组件
              </MenuItem>
              <MenuDivider />
              <MenuItem icon={<ExtensionsIcon />} onClick={run(onOpenExtensions)}>
                工具与插件
              </MenuItem>
            </MenuPanel>
          </MenuButton>
        )}
      </div>

      {/* 空出来的整条都是拖拽区。两边按钮自己会挡住拖拽，见 Tauri 的 drag.js。 */}
      <div data-tauri-drag-region className="h-full min-w-0 flex-1" />

      <div className="flex h-full shrink-0 items-center">
        <button
          onClick={() => void minimize()}
          className={`${winBtn} ${winBtnHover}`}
          data-tip="最小化"
          aria-label="最小化"
        >
          <MinimizeIcon className="h-3.5 w-3.5" />
        </button>
        <button
          onClick={() => void toggleMaximize()}
          className={`${winBtn} ${winBtnHover}`}
          data-tip={maximized ? "还原" : "最大化"}
          aria-label={maximized ? "还原" : "最大化"}
        >
          {maximized ? (
            <RestoreIcon className="h-3.5 w-3.5" />
          ) : (
            <MaximizeIcon className="h-3.5 w-3.5" />
          )}
        </button>
        <button
          onClick={() => void hideToTray()}
          className={`${winBtn} hover:bg-[#e81123] hover:text-white active:bg-[#c50f1f]`}
          data-tip="关闭（藏到托盘，继续在后台运行）"
          aria-label="关闭"
        >
          <XIcon className="h-3.5 w-3.5" />
        </button>
      </div>
    </div>
  );
}

/** 拖拽落点：根节点之间的一根竖条，松手后工具就插在这里。 */
function InsertMarker() {
  return (
    <span
      aria-hidden
      className="my-1.5 h-5 w-0.5 shrink-0 rounded-full bg-accent"
    />
  );
}

/** 标题栏左侧的上一/下一视图按钮。禁用时只留一个很淡的箭头，不跳也不吃点击。 */
function ViewNavButton({
  label,
  disabled,
  onClick,
  children,
}: {
  label: string;
  disabled: boolean;
  onClick: () => void;
  children: React.ReactNode;
}) {
  return (
    <button
      onClick={onClick}
      disabled={disabled}
      data-tip={label}
      aria-label={label}
      className={`flex h-7 w-7 items-center justify-center rounded-md ${
        disabled
          ? "cursor-default text-muted/40"
          : "cursor-pointer text-ink hover:bg-selected"
      }`}
    >
      {children}
    </button>
  );
}

function MenuButton({
  label,
  icon,
  ariaLabel,
  chevron = true,
  open,
  onClick,
  onMouseEnter,
  onMouseLeave,
  children,
}: {
  /** 文字菜单。和 `icon` 二选一。 */
  label?: string;
  /** 图标菜单（标题栏的「···」）。 */
  icon?: React.ReactNode;
  ariaLabel?: string;
  /** 文字菜单右侧的下指箭头。标题栏里用户加的组件/模块不画。 */
  chevron?: boolean;
  open: boolean;
  onClick: () => void;
  /** 回到按钮或下拉框里：取消待执行的收起。 */
  onMouseEnter: () => void;
  /** 鼠标离开按钮和下拉框这块区域：延时收起。 */
  onMouseLeave: () => void;
  children: React.ReactNode;
}) {
  return (
    <div
      className="relative h-full"
      onMouseEnter={onMouseEnter}
      onMouseLeave={onMouseLeave}
    >
      <button
        onClick={onClick}
        aria-label={ariaLabel}
        data-tip={ariaLabel}
        className={`flex h-full cursor-pointer items-center gap-1 ${
          icon ? "px-2" : "px-2.5"
        } text-[12px] text-ink ${
          // 选中（菜单开着）和悬停统一用更深的选中底（用户 2026-11-12：
          // 移入和点下去要一样）。字色始终是正文色。
          open ? "bg-selected" : "hover:bg-selected"
        }`}
      >
        {icon ?? (
          <>
            {label}
            {chevron && <ChevronDown className="h-3 w-3" />}
          </>
        )}
      </button>
      {open && children}
    </div>
  );
}

function MenuPanel({
  children,
  overhang = false,
  onMouseLeave,
}: {
  children: React.ReactNode;
  /**
   * 允许子元素伸出面板：组件菜单里的模块要往右侧弹工具子菜单，
   * 不能再 `overflow-hidden` 把子菜单裁掉。
   */
  overhang?: boolean;
  onMouseLeave?: () => void;
}) {
  // 菜单在左边，所以从按钮左缘往下展开；靠右的话帮助菜单会伸到窗口外面。
  // 宽度统一一档（用户 2026-10-31 定的）：帮助/关于、自加组件/模块、子菜单
  // 都取 200px——比原来的 176px 宽一点、比 224px 窄一点，两边的极端都不取。
  return (
    <div
      onMouseLeave={onMouseLeave}
      className={`menu-pop absolute left-0 top-full z-50 w-[200px] ${
        overhang ? "" : "overflow-hidden"
      } rounded-b-md border border-t-0 border-line bg-canvas py-1 shadow-lg`}
    >
      {children}
    </div>
  );
}

function MenuItem({
  icon,
  onClick,
  title,
  onMouseEnter,
  children,
}: {
  icon?: React.ReactNode;
  onClick: () => void;
  title?: string;
  onMouseEnter?: () => void;
  children: React.ReactNode;
}) {
  return (
    <button
      onClick={onClick}
      title={title}
      onMouseEnter={onMouseEnter}
      className="flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-[12px] text-ink hover:bg-hover"
    >
      {icon && <span className="shrink-0 text-ink">{icon}</span>}
      {children}
    </button>
  );
}

function MenuDivider() {
  return <div className="my-1 border-t border-line/60" />;
}
