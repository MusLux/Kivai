import { useState } from "react";
import { errText } from "../lib/ipc";
import type { Project, Session } from "../types";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import { CheckIcon, TrashIcon, XIcon } from "./icons";

/**
 * 改名小窗口的统一外壳（会话 / 项目共用）。
 *
 * 校验、报错、保存/取消、Enter 提交都只在这里写一份：两处改名除了标题和
 * 空名校验的措辞，行为必须一模一样。入口各自包一层薄封装（下面两个导出）。
 */
function RenameDialog({
  heading,
  initial,
  ariaLabel,
  emptyHint,
  onClose,
  onSave,
}: {
  heading: string;
  initial: string;
  ariaLabel: string;
  emptyHint: string;
  onClose: () => void;
  /** 抛出的错误显示在框里；成功后由这里自己关框。 */
  onSave: (name: string) => Promise<void>;
}) {
  const [name, setName] = useState(initial);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function save() {
    const next = name.trim();
    if (!next) {
      setError(emptyHint);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await onSave(next);
      onClose();
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div className="dialog-card w-[440px] rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">{heading}</span>
          <button
            onClick={onClose}
            className="cursor-pointer text-muted hover:text-ink"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-4 w-4" />
          </button>
        </div>

        <div className="space-y-3 p-4">
          <div className="rounded border border-line bg-panel px-2.5 py-1.5 focus-within:border-accent">
            <input
              autoFocus
              value={name}
              onChange={(e) => setName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") void save();
              }}
              className="w-full bg-transparent text-[13px] text-ink outline-none"
              aria-label={ariaLabel}
            />
          </div>

          {error && (
            <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
              {error}
            </div>
          )}

          {/* 底部按钮靠右，取消在左、主操作在右（用户 2026-11-18 定）。 */}
          <div className="flex items-center justify-end gap-2 border-t border-line/60 pt-3">
            <button
              onClick={onClose}
              className="flex cursor-pointer items-center gap-1.5 rounded border border-line px-3 py-1.5 text-[12px] hover:bg-panel"
            >
              <XIcon className="h-3.5 w-3.5" />
              取消
            </button>
            <button
              onClick={() => void save()}
              disabled={busy || !name.trim()}
              className="flex cursor-pointer items-center gap-1.5 rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
            >
              <CheckIcon className="h-3.5 w-3.5" />
              {busy ? "保存中…" : "保存"}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

/**
 * 重命名会话。
 *
 * 左栏会话行的 `··· → 重命名` 和 AI 交互界面标题旁边那支铅笔共用这一个框。
 * 左栏原来的行内改名已经取消——双击会话和单击一样，只选中打开。
 */
export function SessionRenameDialog({
  session,
  onClose,
  onSave,
}: {
  session: Session;
  onClose: () => void;
  onSave: (title: string) => Promise<void>;
}) {
  return (
    <RenameDialog
      heading="编辑会话名称"
      initial={session.title}
      ariaLabel="会话名称"
      emptyHint="会话名称不能是空的。"
      onClose={onClose}
      onSave={onSave}
    />
  );
}

/** 编辑项目名称。左栏项目行 `··· → 重命名` 打开，和会话改名是同一个外壳。 */
export function ProjectRenameDialog({
  project,
  onClose,
  onSave,
}: {
  project: Project;
  onClose: () => void;
  onSave: (name: string) => Promise<void>;
}) {
  return (
    <RenameDialog
      heading="编辑项目名称"
      initial={project.name}
      ariaLabel="项目名称"
      emptyHint="项目名称不能是空的。"
      onClose={onClose}
      onSave={onSave}
    />
  );
}

/**
 * 删除会话的确认框。
 *
 * 触发点是左栏会话 `···` 菜单里的「删除」。删除不可恢复，所以必须在这里再问
 * 一次。框体和「删除项目」完全一致（共用 `ConfirmDialog`）——用户 2026-11-18
 * 定：两处删除窗口必须是同一套东西。
 */
export function SessionDeleteDialog({
  session,
  onCancel,
  onConfirm,
}: {
  session: Session;
  onCancel: () => void;
  /** 抛出的错误显示在框里；成功后由调用方关框。 */
  onConfirm: () => Promise<void>;
}) {
  return (
    <ConfirmActionDialog
      title={`删除会话 · ${session.title}`}
      actionLabel="删除"
      busyLabel="删除中…"
      tone="danger"
      icon={<TrashIcon className="h-3.5 w-3.5" />}
      onCancel={onCancel}
      onConfirm={onConfirm}
    >
      <div>这条会话和它的全部消息会一起删掉。</div>
      <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
        删除不可恢复。
      </div>
      <div className="text-muted">
        正在生成或排队中的轮次会立即停止；产出记录和子 Agent 定义不会跟着删。
      </div>
    </ConfirmActionDialog>
  );
}
