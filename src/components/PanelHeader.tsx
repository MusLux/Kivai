import { HelpIcon, PanelRightIcon } from "./icons";

/**
 * 右侧功能面板（扩展 / 产出 / 记忆 / 任务看板）统一的标题行。
 *
 * 版面标准（用户 2026-10-30 定的）：左边面板名，最右边 24×24 的「收起侧边栏」；
 * 说明按钮的提示和无障碍名称都是「某某说明」，点开的弹框标题也用它（内容由各
 * 面板的 `PanelHelpDialog` 提供）。「?」说明按钮紧挨在面板名右边（用户
 * 2026-12-20 定的：原来和收起并排在最右边，离标题太远）。
 *
 * 面板自己的操作不放标题行（看板的清理 2026-11-28 挪进了统计行右侧），
 * 标题行只留说明和收起。
 *
 * 几个面板都走这里，别各画一套：以前产出/记忆的标题行内边距不一样
 * （`py-3` vs `py-2.5`），并排切换时标题会上下跳一下。
 */
export function PanelHeader({
  title,
  /** 有说明时传（比如「产出说明」）；这个字符串同时是 tooltip、aria-label。 */
  helpLabel,
  onHelp,
  onClose,
}: {
  title: string;
  helpLabel?: string;
  onHelp?: () => void;
  onClose: () => void;
}) {
  return (
    <div className="flex shrink-0 items-center justify-between border-b border-line/60 px-3 py-2.5">
      <div className="flex min-w-0 items-center gap-1">
        <span className="truncate font-semibold tracking-wide">{title}</span>
        {helpLabel && onHelp && (
          <button
            onClick={onHelp}
            className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink"
            data-tip={helpLabel}
            aria-label={helpLabel}
          >
            <HelpIcon className="h-3.5 w-3.5" />
          </button>
        )}
      </div>
      <div className="flex shrink-0 items-center gap-1">
        <button
          onClick={onClose}
          className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
          data-tip="收起侧边栏"
          aria-label="收起侧边栏"
        >
          <PanelRightIcon className="h-3.5 w-3.5" />
        </button>
      </div>
    </div>
  );
}
