import { PanelHelpDialog } from "./PanelHelpDialog";

/**
 * 任务看板标题旁「?」打开的说明。
 *
 * 原来面板最下面常驻一句提示（状态随会话更新、清理只动看板），
 * 2026-11-28 收进这里：和产出/记忆面板一样，面板正文只留列表和统计。
 */
export function TaskBoardHelpDialog({ onClose }: { onClose: () => void }) {
  return (
    <PanelHelpDialog title="任务看板说明" onClose={onClose}>
      <section>
        <p>状态随会话实时更新；要调整任务就在对话里说。</p>
        <p className="mt-2 text-muted">
          清掉的只是看板上的条目，会话里照常能看到。
        </p>
      </section>
    </PanelHelpDialog>
  );
}
