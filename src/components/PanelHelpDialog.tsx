import { useEffect, useId } from "react";
import { createPortal } from "react-dom";
import { XIcon } from "./icons";

/**
 * 右侧功能面板（扩展 / 产出 / 记忆 / 任务看板）标题旁的「?」打开的说明框。
 *
 * 各面板共用这一个壳：标题、关闭按钮、可滚动的正文，尺寸和留白完全一样。
 * 各面板只管往 `children` 里放自己的说明内容——这样「标题行放 ?，
 * 点开是「某某说明」」就是版面标准，而不是每个面板各画一套。
 *
 * 弹窗是 modal 的：Esc 必须用捕获阶段拦住。`App.tsx` 的 Esc 链会把
 * `extensionsOpen` / `outputsOpen` / `memoryOpen` 关掉；如果这里只在冒泡阶段
 * 处理，按一次 Esc 会连整个面板一起收起来。
 */
export function PanelHelpDialog({
  title,
  onClose,
  children,
}: {
  /** 对话框标题，同时也是「这是什么」的答案，比如「产出说明」。 */
  title: string;
  onClose: () => void;
  children: React.ReactNode;
}) {
  const titleId = useId();

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopImmediatePropagation();
      onClose();
    };
    // 捕获阶段：先于 App.tsx 那条放在 window 冒泡阶段的 Esc 链。
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  return createPortal(
    <div
      // `.dialog-backdrop` 也是 BrowserView 用来让原生子视图让位的标记。
      className="dialog-backdrop fixed inset-0 z-50 flex items-center justify-center p-8"
      onClick={onClose}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        className="dialog-card flex max-h-[82vh] w-[620px] max-w-full flex-col overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex shrink-0 items-center justify-between border-b border-line px-4 py-3">
          <span id={titleId} className="font-semibold">
            {title}
          </span>
          <button
            onClick={onClose}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="min-h-0 flex-1 space-y-5 overflow-y-auto px-5 py-4 text-[12.5px] leading-relaxed">
          {children}
        </div>
      </div>
    </div>,
    document.body,
  );
}
