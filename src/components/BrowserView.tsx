/**
 * 主窗口里的浏览器。**外框（标签页、地址栏、错误条）完全是 Kivai 自己画的**，
 * 加载的代码里没有一行来自扩展包；网页本身由系统 WebView2 渲染成一块**原生
 * 子视图**，直接盖在 HTML 上面。
 *
 * 由此带来的三条规矩，改这个组件时别破坏：
 *
 * 1. **原生子视图永远在最上层**，z-index 对它无效。对话框、浮层菜单、切到别的
 *    工具时，只能整块把它藏起来（`browser_set_visible`）——下面的遮罩检测就是
 *    干这个的。
 * 2. **位置要用 logical px**：主 webview 被 `setZoom(fontZoom(fontScale))` 整体
 *    缩放过，所以 `getBoundingClientRect()` 的 CSS px 要乘这个 zoom 再交给后端。
 * 3. **默认只有用户能驱动**：这里的每个按钮都走 `browser_*` 命令，后端只认内置
 *    进程。模型的入口是另一条路——`kivai_read_page` 只读当前页（要用户明说要看），
 *    完全权限下另有 `kivai_browser` 做导航和标签页（同样只认内置进程）。
 *
 * 这个形态下不加载任何包里的代码（和终端一样），页面里也不会出现任何扩展包的字样。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import type {
  BrowserStateEvent,
  BrowserTabInfo,
  BrowserTabsInfo,
  EmbeddedProcessInfo,
} from "../types";
import { api } from "../lib/ipc";
import { fontZoom, type FontScale } from "../lib/preferences";
import {
  ChevronLeft,
  ChevronRight,
  ExternalLinkIcon,
  PlusIcon,
  RefreshIcon,
  XIcon,
} from "./icons";

/** 一个进程最多开几个标签页。原生子视图不是免费的，给个上限。 */
const MAX_TABS = 12;

/** App 发来的一次打开请求（标题栏「操作文档」或正文链接）。`nonce` 让同样的地址也能再触发一次。 */
export type ManualRequest = { url: string; nonce: number };

/** 地址栏轮询间隔。站点用 `history.pushState` 换地址时 Tauri 不发事件。 */
const POLL_MS = 1200;

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function tabLabel(tab: BrowserTabInfo): string {
  if (tab.title.trim()) return tab.title.trim();
  if (tab.url) {
    try {
      return new URL(tab.url).host || tab.url;
    } catch {
      return tab.url;
    }
  }
  return "新标签页";
}

/**
 * 能用系统默认程序打开：普通网页，以及随包操作文档（浏览器只放行这一个
 * 本地文件，所以 `file:` 不会带进别的东西）。
 */
function canOpenExternal(url: string | null): url is string {
  if (!url) return false;
  const lower = url.toLowerCase();
  return (
    lower.startsWith("http://") ||
    lower.startsWith("https://") ||
    lower.startsWith("file:")
  );
}

/**
 * 现在有没有 HTML 层挡在浏览器区域上面。
 *
 * 原生子视图盖不到这些东西，所以它们一出现就得让位：
 * - 全部对话框共用的 `.dialog-backdrop`；
 * - 自己写的全屏点击层（打了 `data-native-cover`，比如扩展面板的分类浮层）；
 * - 和浏览器内容区相交的 `.menu-pop`（浮层菜单统一用这个类）。菜单要能点、
 *   能看全，相交就让位——哪怕只是探进来一角（用户 2026-12-18 选的 A）。
 *
 * 悬停提示（`[role='tooltip']`）**不算**：它一出现就藏浏览器的话，鼠标划过
 * 左侧工具栏的图标（尤其侧栏收起时）整个网页就空白，停在图标上一直空、
 * 移开才恢复。提示贴边伸进内容区的那一截被网页盖住，比整块变空强
 * （用户 2026-12-18）。终端是 iframe，没有这套机制，所以不会变空。
 */
function isCovered(box: HTMLElement | null): boolean {
  if (document.querySelector(".dialog-backdrop")) return true;
  if (document.querySelector("[data-native-cover]")) return true;
  if (!box) return false;
  const r = box.getBoundingClientRect();
  for (const overlay of document.querySelectorAll(".menu-pop")) {
    const m = overlay.getBoundingClientRect();
    if (m.width === 0 && m.height === 0) continue;
    if (m.left < r.right && m.right > r.left && m.top < r.bottom && m.bottom > r.top) {
      return true;
    }
  }
  return false;
}

export function BrowserView({
  process,
  active,
  fontScale,
  manualRequest,
  onManualHandled,
  onClose,
}: {
  process: EmbeddedProcessInfo;
  active: boolean;
  /** 界面字号档位：原生子视图的坐标要按它的 zoom 换算。 */
  fontScale: FontScale;
  /** 非空时在这个浏览器里打开这个地址（操作文档或正文链接，由 App 发来）。 */
  manualRequest: ManualRequest | null;
  /** 这一次请求已经接手，App 可以把它清掉了（避免组件重挂时再打开一次）。 */
  onManualHandled: () => void;
  /** 关掉最后一个标签页时关闭整个工具进程。 */
  onClose: () => Promise<void>;
}) {
  const processId = process.processId;
  const [tabs, setTabs] = useState<BrowserTabInfo[]>([]);
  const [activeTab, setActiveTab] = useState<string | null>(null);
  /**
   * 地址栏里用户正在打的字；`null` = 没在编辑，显示当前页地址。
   * 轮询回来的新地址只改 `tabs`，不会动这里——否则打到一半会被覆盖。
   */
  const [draft, setDraft] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** 初始状态对齐完了才允许发可见性/轮询，免得一上来就用空状态盖掉后端。 */
  const [ready, setReady] = useState(false);
  const [covered, setCovered] = useState(false);

  const boxRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  /** StrictMode 会把挂载 effect 跑两遍；这个 ref 跨两次重放保留，别开两个标签。 */
  const booted = useRef(false);

  const applyInfo = useCallback((info: BrowserTabsInfo) => {
    setTabs(info.tabs);
    setActiveTab(info.activeTabId);
  }, []);

  const activeTabInfo = tabs.find((t) => t.tabId === activeTab) ?? null;

  // ── 启动：先藏、再订阅、再对齐 ────────────────────────────
  useEffect(() => {
    // StrictMode 第二次重放时，监听那一份由下面的独立 effect 负责；这里只管
    // 「建标签/恢复标签」这一件事，不能跑两遍。
    if (booted.current) return;
    booted.current = true;
    void (async () => {
      try {
        // 主 webview 重载后 Rust 侧的子视图还活着，先藏住，等对齐完再说。
        await api.browserSetVisible(processId, false);
        const info = await api.browserTabList(processId);
        if (info.tabs.length === 0) {
          const tab = await api.browserTabOpen(processId);
          setTabs([tab]);
          setActiveTab(tab.tabId);
        } else {
          applyInfo(info);
        }
        setReady(true);
        inputRef.current?.focus();
      } catch (e) {
        setError(errText(e));
      }
    })();
  }, [processId, applyInfo]);

  // ── 状态事件：只认本进程的 ────────────────────────────────
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void listen<BrowserStateEvent>("browser:state", (event) => {
      const s = event.payload;
      if (s.processId !== processId) return;
      setTabs((prev) => {
        if (!prev.some((t) => t.tabId === s.tabId)) return prev;
        return prev.map((t) =>
          t.tabId === s.tabId
            ? {
                tabId: s.tabId,
                url: s.url,
                title: s.title,
                canBack: s.canBack,
                canForward: s.canForward,
                loading: s.loading,
                loaded: s.loaded,
              }
            : t,
        );
      });
    }).then((u) => {
      if (cancelled) u();
      else unlisten = u;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [processId]);

  // ── 尺寸：CSS px × zoom = logical px ──────────────────────
  const sendBounds = useCallback((): Promise<void> => {
    const el = boxRef.current;
    if (!el) return Promise.resolve();
    const r = el.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) return Promise.resolve();
    // 别用 devicePixelRatio：要抹掉的是主 webview 的缩放，不是屏幕像素密度。
    const z = fontZoom(fontScale);
    return api
      .browserSetBounds(processId, r.left * z, r.top * z, r.width * z, r.height * z)
      .catch(() => {});
  }, [processId, fontScale]);

  useEffect(() => {
    const el = boxRef.current;
    if (!el) return;
    let raf = 0;
    const schedule = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(sendBounds);
    };
    // 挂载时先量一次：用户第一次导航之前后端就得有 bounds。
    schedule();
    const ro = new ResizeObserver(schedule);
    ro.observe(el);
    // 窗口缩放、侧栏收起都可能只挪位置不改尺寸，ResizeObserver 不响。
    window.addEventListener("resize", schedule);
    return () => {
      cancelAnimationFrame(raf);
      ro.disconnect();
      window.removeEventListener("resize", schedule);
    };
  }, [sendBounds]);

  // ── 打开一个地址（操作文档 / 正文链接） ──────────────────
  // 等启动对齐完、并且布局已经报给后端之后，再新建（或复用空白）标签并导航。
  // `nonce` 让用户再次点同一个链接时能再触发一次。
  const handledManual = useRef<ManualRequest | null>(null);
  useEffect(() => {
    if (!ready || !manualRequest || handledManual.current === manualRequest) {
      return;
    }
    handledManual.current = manualRequest;
    const request = manualRequest;
    onManualHandled();
    void (async () => {
      try {
        await sendBounds();
        let tab = activeTabInfo && !activeTabInfo.url ? activeTabInfo : null;
        if (!tab) {
          const created = await api.browserTabOpen(processId);
          setTabs((prev) => [...prev, created]);
          setActiveTab(created.tabId);
          tab = created;
        }
        mergeTab(
          await api.browserNavigate(processId, tab.tabId, request.url),
        );
        setDraft(null);
        setError(null);
      } catch (e) {
        setError(errText(e));
      }
    })();
  }, [ready, manualRequest, processId, activeTabInfo, sendBounds, onManualHandled]);

  // ── 遮罩检测：原生层盖不到 HTML，只能自己让位 ──────────────
  useEffect(() => {
    if (!active) {
      setCovered(false);
      return;
    }
    let raf = 0;
    const check = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(() => setCovered(isCovered(boxRef.current)));
    };
    check();
    const mo = new MutationObserver(check);
    mo.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["class", "style", "hidden"],
    });
    window.addEventListener("resize", check);
    return () => {
      cancelAnimationFrame(raf);
      mo.disconnect();
      window.removeEventListener("resize", check);
    };
  }, [active]);

  // ── 可见性：真正的开关只在这一处 ──────────────────────────
  const shouldShow = active && ready && !covered;
  useEffect(() => {
    if (!ready) return;
    void api.browserSetVisible(processId, shouldShow).catch(() => {});
  }, [processId, ready, shouldShow]);

  // ── 轮询：SPA 换地址不会触发事件 ─────────────────────────
  useEffect(() => {
    if (!ready || !shouldShow) return;
    let cancelled = false;
    const id = window.setInterval(() => {
      void api
        .browserTabList(processId)
        .then((info) => {
          if (!cancelled) applyInfo(info);
        })
        .catch(() => {
          // 轮询失败不弹错：下一拍还会试。
        });
      // 位置也跟着对一次：有些布局变化两者都不响。
      sendBounds();
    }, POLL_MS);
    return () => {
      cancelled = true;
      window.clearInterval(id);
    };
  }, [processId, ready, shouldShow, applyInfo, sendBounds]);

  // ── 操作 ─────────────────────────────────────────────────
  async function openTab() {
    if (tabs.length >= MAX_TABS) {
      setError(`标签页最多开 ${MAX_TABS} 个。`);
      return;
    }
    try {
      const tab = await api.browserTabOpen(processId);
      setTabs((prev) => [...prev, tab]);
      setActiveTab(tab.tabId);
      setDraft(null);
      setError(null);
      inputRef.current?.focus();
    } catch (e) {
      setError(errText(e));
    }
  }

  async function selectTab(tabId: string) {
    setActiveTab(tabId);
    setDraft(null);
    setError(null);
    try {
      await api.browserSetActive(processId, tabId);
    } catch (e) {
      setError(errText(e));
    }
  }

  async function closeTab(tabId: string) {
    try {
      const info = await api.browserTabClose(processId, tabId);
      applyInfo(info);
      setDraft(null);
      setError(null);
      // 最后一个标签页关掉就是关掉整个工具进程（用户 2026-12-12 定）。
      if (info.tabs.length === 0) await onClose();
    } catch (e) {
      setError(errText(e));
    }
  }

  /**
   * 「前往」。
   *
   * 空地址、或地址与当前页相同 → 后端会当成刷新（判据只在后端一处）。
   * 正常不会出现零标签页（关掉最后一个标签页会直接关掉工具进程），下面的
   * 「零标签页就新建」只是兜底，别让极端情况下回车什么都不发生。
   */
  async function go() {
    const text = (draft ?? activeTabInfo?.url ?? "").trim();
    if (!text) {
      inputRef.current?.focus();
      return;
    }
    try {
      let tab = activeTabInfo;
      if (!tab) {
        if (tabs.length > 0) {
          // 有标签但没选中：回到第一个，不给它再开一个。
          tab = tabs[0];
          await api.browserSetActive(processId, tab.tabId);
          setActiveTab(tab.tabId);
        } else {
          const created = await api.browserTabOpen(processId);
          setTabs((prev) => [...prev, created]);
          setActiveTab(created.tabId);
          tab = created;
        }
      }
      const info = await api.browserNavigate(processId, tab.tabId, text);
      mergeTab(info);
      setDraft(null);
      setError(null);
      inputRef.current?.blur();
    } catch (e) {
      setError(errText(e));
    }
  }

  function mergeTab(info: BrowserTabInfo) {
    setTabs((prev) => prev.map((t) => (t.tabId === info.tabId ? info : t)));
  }

  async function back() {
    const tab = activeTabInfo;
    if (!tab) return;
    try {
      mergeTab(await api.browserBack(processId, tab.tabId));
      setDraft(null);
      setError(null);
    } catch (e) {
      setError(errText(e));
    }
  }

  async function forward() {
    const tab = activeTabInfo;
    if (!tab) return;
    try {
      mergeTab(await api.browserForward(processId, tab.tabId));
      setDraft(null);
      setError(null);
    } catch (e) {
      setError(errText(e));
    }
  }

  const externalReady =
    activeTabInfo !== null && canOpenExternal(activeTabInfo.url);

  async function openExternal() {
    const tab = activeTabInfo;
    if (!tab || !externalReady) return;
    try {
      await api.browserOpenExternal(processId, tab.tabId);
      setError(null);
    } catch (e) {
      setError(errText(e));
    }
  }

  // 地址栏显示什么：没在编辑时跟着当前页走。
  const address = draft ?? activeTabInfo?.url ?? "";

  return (
    <div
      className={`absolute inset-0 flex flex-col bg-canvas ${
        active ? "z-10" : "pointer-events-none z-0 opacity-0"
      }`}
      // 整块盖住对话区的视图：换外观时保持近乎不透明，别让底下的字透上来。
      data-surface="cover"
      // 网页是原生子视图，画在 HTML 上面；工具栏的悬停提示必须往上画，
      // 否则会掉进网页区域被整块挡住（见 Tooltip.tsx）。
      data-tip-pos="above"
      inert={!active}
      aria-hidden={!active}
    >
      {/* 标签条：在地址栏上方。数值和会话计划栏一致，但独立一份定义
          （`.tool-topbar`），因为它不再和计划栏落在同一个位置。 */}
      <div className="tool-topbar gap-1 px-2" data-surface="panel">
        {/* 不要 `flex-1`：那会把「＋」推到行尾。这里让标签条按内容宽度走，
            「＋」就紧跟在最后一个标签页右边（标签多了由 overflow 滚动）。 */}
        <div className="flex min-w-0 items-center gap-1 overflow-x-auto">
          {tabs.map((tab) => {
            const on = tab.tabId === activeTab;
            const label = tabLabel(tab);
            return (
              <div
                key={tab.tabId}
                className={`group flex shrink-0 items-center gap-0.5 rounded-md border px-1.5 py-0.5 ${
                  on
                    ? "border-line bg-canvas text-ink"
                    : "border-transparent text-muted hover:bg-canvas/60"
                }`}
              >
                <button
                  onClick={() => void selectTab(tab.tabId)}
                  className="max-w-44 cursor-pointer truncate text-[11px]"
                  data-tip={label}
                >
                  {label}
                </button>
                <button
                  onClick={() => void closeTab(tab.tabId)}
                  className="flex cursor-pointer items-center justify-center rounded p-0.5 text-muted opacity-0 group-hover:opacity-100 hover:text-danger"
                  aria-label={`关闭 ${label}`}
                  data-tip="关掉这个标签页"
                >
                  <XIcon className="h-3 w-3" />
                </button>
              </div>
            );
          })}
        </div>
        <button
          onClick={() => void openTab()}
          className="flex h-5 w-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-accent"
          aria-label="新建标签页"
          data-tip="新建标签页"
        >
          <PlusIcon className="h-3.5 w-3.5" />
        </button>
      </div>

      {error && (
        <div className="shrink-0 border-b border-line bg-canvas px-3 py-1.5 text-[11px] text-danger">
          {error}
        </div>
      )}

      {/* 地址栏：‹ › ↻ [地址] ↗ */}
      <form
        className="flex shrink-0 items-center gap-1.5 border-b border-line bg-panel px-2 py-1"
        onSubmit={(e) => {
          e.preventDefault();
          void go();
        }}
      >
        <button
          type="button"
          onClick={() => void back()}
          disabled={!activeTabInfo?.canBack}
          className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-ink disabled:cursor-default disabled:opacity-40 disabled:hover:bg-transparent disabled:hover:text-muted"
          aria-label="后退"
          data-tip="后退"
        >
          <ChevronLeft className="h-3.5 w-3.5" />
        </button>
        <button
          type="button"
          onClick={() => void forward()}
          disabled={!activeTabInfo?.canForward}
          className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-ink disabled:cursor-default disabled:opacity-40 disabled:hover:bg-transparent disabled:hover:text-muted"
          aria-label="前进"
          data-tip="前进"
        >
          <ChevronRight className="h-3.5 w-3.5" />
        </button>
        {/* 前往：地址没变或为空就是刷新。
            `onMouseDown` 挡住默认的焦点切换：否则点下去先把输入框 blur 掉、
            草稿被清成 null，`go()` 读到的就成了当前页地址——用户打的字白打。 */}
        <button
          type="button"
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => void go()}
          className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-ink"
          aria-label="前往"
          data-tip="前往（地址没变或为空时刷新当前页）"
        >
          <RefreshIcon className="h-3.5 w-3.5" />
        </button>
        <input
          ref={inputRef}
          value={address}
          onChange={(e) => setDraft(e.target.value)}
          onFocus={(e) => {
            setDraft(e.target.value);
            e.target.select();
          }}
          onBlur={() => setDraft(null)}
          spellCheck={false}
          autoComplete="off"
          placeholder="输入 HTTP(S) 地址"
          aria-label="地址"
          className="h-6 min-w-0 flex-1 rounded-full border border-line bg-canvas px-3 text-[12px] text-ink outline-none placeholder:text-muted focus:border-accent"
        />
        {/* 最右：系统默认浏览器打开。没有打开过有效地址时不可用。 */}
        <button
          type="button"
          onClick={() => void openExternal()}
          disabled={!externalReady}
          className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-canvas hover:text-ink disabled:cursor-default disabled:opacity-40 disabled:hover:bg-transparent disabled:hover:text-muted"
          aria-label="在系统浏览器中打开"
          data-tip="在系统浏览器中打开"
        >
          <ExternalLinkIcon className="h-3.5 w-3.5" />
        </button>
      </form>

      {/* 内容区：原生子视图会盖在这块上，这里只放它背后的占位提示。 */}
      <div ref={boxRef} className="relative min-h-0 flex-1">
        {tabs.length === 0 ? (
          <div className="absolute inset-0 flex flex-col items-center justify-center gap-2 text-[12px] text-muted">
            <span>没有打开的标签页。</span>
            <button
              onClick={() => void openTab()}
              className="cursor-pointer rounded border border-line px-2 py-1 text-muted hover:border-accent hover:text-accent"
            >
              新建标签页
            </button>
          </div>
        ) : !activeTabInfo?.loaded ? (
          <div className="absolute inset-0 flex flex-col items-center justify-center gap-1 text-[12px] text-muted">
            {activeTabInfo?.loading ? (
              <span>正在打开…</span>
            ) : (
              <>
                <span>输入地址开始浏览。</span>
                <span className="text-[11px]">
                  页面由系统浏览器引擎渲染，登录状态会自动保存。
                </span>
              </>
            )}
          </div>
        ) : (
          // 页面已加载：原生层铺满，这块什么都不画，只在加载中留个提示。
          activeTabInfo.loading && (
            <div className="absolute inset-0 flex items-start justify-center pt-6 text-[12px] text-muted">
              <span>正在打开…</span>
            </div>
          )
        )}
      </div>
    </div>
  );
}
