import { useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { api, errText } from "../lib/ipc";
import type { Project } from "../types";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import {
  ArchiveIcon,
  CheckIcon,
  FolderIcon,
  FolderPlusIcon,
  TrashIcon,
  XIcon,
} from "./icons";

/**
 * 「新建项目」和「修改目录」共用的一张表单。
 *
 * 两件事的字段几乎一样（名字 + 目录），差别只在：改目录时名字不让动。分成两个
 * 组件的话，目录选择、校验、报错这几段会各写一份，而它们迟早会走样。
 *
 * 目录用系统选择框而不是手打：Windows 路径手打太容易错（反斜杠、盘符、结尾斜杠），
 * 打错的后果是这个项目下的会话静默拿不到工作目录。和设置里的工作目录同一条规矩。
 */
export type ProjectDialogState =
  | {
      mode: "create";
      /**
       * 建完之后要把哪条会话挂进新项目。
       *
       * 只有输入框「＋ → 项目」这条路会带：用户正在聊，建项目是为了让**当前**这条
       * 会话换个目录继续，不是另开一条。侧边栏的「新建项目」不带，那边照旧建一条
       * 新会话（见 `App.tsx` 的 `projectCreated`）。
       */
      attachSessionId?: string;
    }
  | { mode: "path"; project: Project };

export function ProjectDialog({
  state,
  onClose,
  onCreated,
  onPathChanged,
}: {
  state: ProjectDialogState;
  onClose: () => void;
  onCreated: (project: Project) => void;
  /** 目录改成功了。后端已经规范化并校验过。 */
  onPathChanged: (project: Project, path: string) => void;
}) {
  const editing = state.mode === "path" ? state.project : null;
  const [name, setName] = useState("");
  const [path, setPath] = useState(editing?.path ?? "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function chooseDir() {
    setError(null);
    try {
      const picked = await open({
        directory: true,
        multiple: false,
        title: editing ? "给这个项目换一个目录" : "选一个项目目录",
        defaultPath: path || undefined,
      });
      // 取消时返回 null，不是错误
      if (typeof picked !== "string") return;
      setPath(picked);
    } catch (e) {
      setError(errText(e));
    }
  }

  async function save() {
    if (!path.trim()) {
      setError("先选一个项目目录。");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      if (editing) {
        await api.setProjectPath(editing.id, path.trim());
        onPathChanged(editing, path.trim());
      } else {
        const p = await api.createProject(name.trim(), path.trim());
        onCreated(p);
      }
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  const canSave = path.trim() !== "" && (editing !== null || name.trim() !== "");

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div className="dialog-card w-[520px] rounded-lg border border-line bg-canvas shadow-2xl">
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <span className="font-semibold">
            {editing ? `修改目录 · ${editing.name}` : "新建项目"}
          </span>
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
          {!editing && (
            <label className="block">
              <div className="mb-1 text-[11px] text-muted">项目名称</div>
              <div className="rounded border border-line bg-panel px-2.5 py-1.5 focus-within:border-accent">
                <input
                  autoFocus
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder="比如：Kivai、毕业论文"
                  className="w-full bg-transparent text-[13px] outline-none placeholder:text-muted/70"
                />
              </div>
            </label>
          )}

          <div>
            <div className="mb-1 text-[11px] text-muted">项目目录</div>
            <div className="flex items-center gap-2">
              <div
                className={`min-w-0 flex-1 selectable truncate rounded border border-line bg-panel px-2.5 py-1.5 font-mono text-[12px] ${
                  path ? "" : "text-muted"
                }`}
                data-tip={path || undefined}
              >
                {path || "还没有选目录"}
              </div>
              <button
                onClick={() => void chooseDir()}
                disabled={busy}
                className="flex shrink-0 cursor-pointer items-center gap-1 rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
              >
                <FolderIcon className="h-3.5 w-3.5" />
                选择…
              </button>
            </div>
            <div className="mt-1.5 text-[11px] leading-relaxed text-muted">
              这个项目下的会话只在这个目录里工作。别的项目目录、以及设置里那个全局
              工作目录，都不在它的范围内。
              {editing && (
                <>
                  <br />
                  改完之后，这个项目下已有的会话立刻跟着新目录走——它们只记项目 id，
                  目录每次现查。
                </>
              )}
            </div>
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
              disabled={!canSave || busy}
              className="flex cursor-pointer items-center gap-1.5 rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
            >
              {editing ? (
                <CheckIcon className="h-3.5 w-3.5" />
              ) : (
                <FolderPlusIcon className="h-3.5 w-3.5" />
              )}
              {busy ? "保存中…" : editing ? "保存目录" : "创建项目"}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

/**
 * 归档 / 删除的确认框。
 *
 * 两件事在这里共用一档，因为**讲清楚区别**正是这个框的责任：归档是只读保留
 * （能恢复），删除是硬删（项目、会话、消息一起走，不可恢复）；两个都**不动磁盘
 * 上的文件**。归档里刻意没有「彻底删除」——用户 2026-10-22 定的，归档只是记录。
 */
export function ProjectConfirmDialog({
  kind,
  project,
  onCancel,
  onConfirm,
}: {
  kind: "archive" | "delete";
  project: Project;
  onCancel: () => void;
  /** 成功与否由它自己处理；抛出来的错误会显示在这个框里。 */
  onConfirm: () => Promise<void>;
}) {
  const archiving = kind === "archive";

  return (
    <ConfirmActionDialog
      title={`${archiving ? "归档项目" : "删除项目"} · ${project.name}`}
      actionLabel={archiving ? "归档" : "删除"}
      busyLabel={archiving ? "归档中…" : "删除中…"}
      tone={archiving ? "accent" : "danger"}
      icon={
        archiving ? (
          <ArchiveIcon className="h-3.5 w-3.5" />
        ) : (
          <TrashIcon className="h-3.5 w-3.5" />
        )
      }
      onCancel={onCancel}
      onConfirm={onConfirm}
    >
      {archiving ? (
        <>
          <div>
            这个项目和它下面的{" "}
            <strong className="text-ink">{project.sessionCount} 条会话</strong>
            会原样保留，变成一份只读记录。
          </div>
          <div className="text-muted">
            归档之后：项目从项目栏里收起来（把视图切到「显示归档项目」就能看到），
            这些会话也不在正常会话列表里；项目不能改名、改目录、新建会话或继续发
            消息。想接着用，点它右边的恢复图标。
          </div>
          <div className="text-muted">
            应用到这个项目的子 Agent 会保留关联，归档期间不可用；恢复项目后自动生效。
          </div>
          <div className="text-muted">磁盘上的文件不会动。</div>
        </>
      ) : (
        <>
          <div>
            这个项目、它下面的{" "}
            <strong className="text-ink">{project.sessionCount} 条会话</strong>
            ，以及这些会话的全部消息，会一起删掉。
          </div>
          <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
            删除不可恢复。归档里也没有「彻底删除」，所以这个操作只在这里。
          </div>
          <div className="text-muted">
            应用到它的子 Agent 不会删除，只会解除和这个项目的关联。
          </div>
          <div className="text-muted">磁盘上的文件不会动。</div>
        </>
      )}
    </ConfirmActionDialog>
  );
}
