import { useState } from "react";
import { errText } from "../lib/ipc";
import { skillScopeLabel } from "../lib/skill-labels";
import type { ArchivedSkillDetail, SkillOrigin } from "../types";
import { Markdown } from "./Markdown";
import { Notice, type NoticeData } from "./Notice";
import {
  ArchiveIcon,
  ArchiveRestoreIcon,
  ChevronLeft,
  TrashIcon,
  XIcon,
} from "./icons";

/**
 * 左栏「归档技能」点进来的只读预览。
 *
 * 归档是一条已经离开技能目录的记录：这里只给看名字/描述/正文，不给改。
 * 头部两个图标——恢复（挪回原位）和删除（彻底删掉，不可恢复，必须确认）。
 * 恢复的规则和自动化面板里那条完全一样（同名冲突拒绝、外部 `.agents`
 * 要有托管快照），判定都在后端，这里只负责把错误原样显示出来。
 */
export function ArchivedSkillPanel({
  detail,
  origin,
  projectName,
  onBack,
  onRestore,
  onDelete,
  notice,
  onDismissNotice,
}: {
  detail: ArchivedSkillDetail;
  origin: SkillOrigin;
  projectName: string | null;
  onBack: () => void;
  /** 恢复：成功后 App 会切到恢复出来的技能编辑器。 */
  onRestore: () => Promise<void>;
  /** 删除：成功后 App 会退出这一屏。 */
  onDelete: () => Promise<void>;
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  const [busy, setBusy] = useState<"restore" | "delete" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);

  const scope = origin === "global" ? "global" : "project";

  async function restore() {
    setBusy("restore");
    setError(null);
    try {
      await onRestore();
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(null);
    }
  }

  async function remove() {
    setBusy("delete");
    setError(null);
    try {
      await onDelete();
    } catch (e) {
      setError(errText(e));
      setBusy(null);
    }
  }

  return (
    // 整屏盖在主区画布里面，不能再铺一层画布：两层半透明白底叠起来会把
    // 背景图闷死，和会话界面不一致（用户 2026-12-11 定）。没有外观时
    // `bg-canvas` 仍是实色。
    <div
      className="absolute inset-0 z-30 flex flex-col bg-canvas"
      data-surface="none"
    >
      <header className="flex items-center gap-3 border-b border-line/50 px-5 py-2.5">
        <button
          onClick={onBack}
          className="flex shrink-0 cursor-pointer items-center gap-1 rounded-md border border-line px-2 py-1 text-[12px] text-muted hover:border-accent hover:text-accent"
        >
          <ChevronLeft className="h-3.5 w-3.5" />
          技能
        </button>
        <ArchiveIcon className="h-4 w-4 shrink-0 text-accent" />
        <span className="min-w-0 flex-1 truncate text-[13px] font-medium">
          {detail.name}
        </span>
        <button
          onClick={() => void restore()}
          disabled={busy !== null}
          aria-label="恢复"
          className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
          data-tip="恢复：挪回原来的技能目录"
        >
          <ArchiveRestoreIcon className="h-3.5 w-3.5" />
        </button>
        <button
          onClick={() => {
            setError(null);
            setConfirmDelete(true);
          }}
          disabled={busy !== null}
          aria-label="删除归档"
          className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
          data-tip="删除归档：不可恢复"
        >
          <TrashIcon className="h-3.5 w-3.5" />
        </button>
        <span className="max-w-[40%] shrink-0 truncate rounded bg-line/40 px-1.5 py-px text-[11px] text-muted">
          {skillScopeLabel(scope, projectName)} · 归档于 {detail.archivedAt}
        </span>
      </header>

      {(notice || error) && (
        <div className="shrink-0 px-5 pt-2.5">
          {error ? (
            <Notice
              notice={{ kind: "error", text: error }}
              onDismiss={() => setError(null)}
            />
          ) : (
            notice && <Notice notice={notice} onDismiss={onDismissNotice} />
          )}
        </div>
      )}

      <div className="min-h-0 flex-1 overflow-y-auto">
        <div className="mx-auto w-full max-w-3xl px-6 py-5">
          <div className="mb-4 rounded-lg border border-line bg-hover px-3 py-2.5 text-[12px] leading-relaxed text-muted">
            这条技能已经归档，只读；模型看不到它，也不会进提示词索引。
            需要继续用时点右上角的恢复图标。
          </div>
          {detail.description && (
            <p className="mb-4 selectable text-[12px] leading-relaxed text-muted">
              {detail.description}
            </p>
          )}
          <div className="selectable">
            <Markdown text={detail.body} />
          </div>
        </div>
      </div>

      {confirmDelete && (
        <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
          <div className="dialog-card w-[420px] rounded-lg border border-line bg-canvas shadow-2xl">
            <div className="flex items-center justify-between border-b border-line px-4 py-3">
              <span className="min-w-0 truncate font-semibold">
                删除归档 · {detail.name}
              </span>
              <button
                onClick={() => setConfirmDelete(false)}
                className="shrink-0 cursor-pointer text-muted hover:text-ink"
                aria-label="关闭"
              >
                <XIcon className="h-4 w-4" />
              </button>
            </div>
            <div className="space-y-3 p-4 text-[12px] leading-relaxed">
              <div>
                会把
                <code className="mx-0.5 rounded bg-hover px-1 py-0.5">
                  .archive/
                </code>
                里的这条归档<strong className="text-ink">彻底删掉</strong>
                ，<strong className="text-danger">删除后不可恢复</strong>。
                还想留着就点「取消」，改用恢复。
              </div>
              {error && (
                <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
                  {error}
                </div>
              )}
              {/* 底部按钮靠右，取消在左、主操作在右（用户 2026-11-18 定）。 */}
              <div className="flex items-center justify-end gap-2 border-t border-line/60 pt-3">
                <button
                  onClick={() => setConfirmDelete(false)}
                  disabled={busy !== null}
                  className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink"
                >
                  取消
                </button>
                <button
                  onClick={() => void remove()}
                  disabled={busy !== null}
                  className="flex cursor-pointer items-center gap-1.5 rounded bg-danger px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  {busy === "delete" ? "删除中…" : "彻底删除"}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
