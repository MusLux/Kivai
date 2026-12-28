import type {
  CSSProperties,
  MouseEvent as ReactMouseEvent,
  ReactNode,
} from "react";
import { CheckIcon } from "./icons";

/**
 * 小浮层菜单的统一外壳与行样式。
 *
 * 以前「视图」「项目操作」「＋」「扩展新增」各写一套，宽度、圆角、内边距和
 * 悬停底色慢慢分叉，改一次要挨个找。以后所有点击弹出的浮层都从这里拿：
 *
 * - 外壳：`rounded-lg border border-line bg-panel py-1 shadow-lg` + `menu-pop` 入场动画；
 * - 行：`px-2.5 py-1.5 text-[12px]`，悬停 `bg-canvas`（危险项是红色）；
 * - 位置和宽度不写死，由调用方用 `className` 给（`absolute right-0 top-full w-44` 等）。
 *
 * `onClose` 传了就会在鼠标移出时收起；输入联想这类不该跟着鼠标走的菜单不传。
 */
export function PopMenu({
  children,
  className = "",
  style,
  onClose,
  label,
}: {
  children: ReactNode;
  /** 只放定位和宽度，别再重复外观类。 */
  className?: string;
  style?: CSSProperties;
  onClose?: () => void;
  label?: string;
}) {
  return (
    <div
      role="menu"
      aria-label={label}
      onMouseLeave={onClose}
      className={`menu-pop overflow-hidden rounded-lg border border-line bg-panel py-1 shadow-lg ${className}`}
      style={style}
    >
      {children}
    </div>
  );
}

export function PopMenuItem({
  children,
  icon,
  onClick,
  title,
  danger = false,
  disabled = false,
  checked = false,
  keepFocus = false,
  onContextMenu,
}: {
  children: ReactNode;
  icon?: ReactNode;
  onClick: () => void;
  /** 原生长提示，给截断的名字用。 */
  title?: string;
  danger?: boolean;
  disabled?: boolean;
  /** 右侧打勾：单选菜单（比如项目视图）用。 */
  checked?: boolean;
  /** 右键这一行：工具栏的进程列表用它在图标旁弹「关闭工具」。 */
  onContextMenu?: (e: ReactMouseEvent<HTMLButtonElement>) => void;
  /**
   * 按下时不让焦点跑掉。输入框上的菜单要传：否则 textarea 先失焦，
   * 菜单可能先被关掉，点击就丢了。
   */
  keepFocus?: boolean;
}) {
  // 选中项用比菜单底更深的底色，悬停项浅一档；两者都不改字色（用户 2026-10-29）。
  // 选中项悬停时保持选中底色，否则鼠标一放上去就像「取消选中了」。
  const tone = danger
    ? "text-danger hover:bg-danger/5 focus-visible:bg-danger/5"
    : checked
      ? "bg-selected text-ink"
      : "text-ink hover:bg-hover focus-visible:bg-hover";
  return (
    <button
      type="button"
      role="menuitem"
      title={title}
      onMouseDown={keepFocus ? (e) => e.preventDefault() : undefined}
      onClick={onClick}
      onContextMenu={onContextMenu}
      disabled={disabled}
      className={`flex w-full cursor-pointer items-center gap-2 px-2.5 py-1.5 text-left text-[12px] outline-none disabled:cursor-not-allowed disabled:opacity-50 ${tone}`}
    >
      {icon && <span className="shrink-0 text-ink">{icon}</span>}
      <span className="min-w-0 flex-1 truncate">{children}</span>
      {checked && <CheckIcon className="h-3 w-3 shrink-0 text-accent" />}
    </button>
  );
}

/** 菜单里的分组标题（「添加」「扩展」这种）。 */
export function PopMenuLabel({ children }: { children: ReactNode }) {
  return (
    <div className="px-2.5 pb-0.5 pt-1.5 text-[10px] tracking-wider text-muted">
      {children}
    </div>
  );
}

export function PopMenuDivider() {
  return <div className="my-1 border-t border-line/60" />;
}
