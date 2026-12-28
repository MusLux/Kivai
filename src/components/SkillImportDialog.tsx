import { useEffect, useRef, useState } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open } from "@tauri-apps/plugin-dialog";
import { api, errText } from "../lib/ipc";
import type {
  Project,
  SkillImportInspection,
  SkillImportReport,
} from "../types";
import { FolderIcon, SkillImportIcon, XIcon } from "./icons";

/**
 * 技能导入（2026-11-23）。
 *
 * 两步走：
 *
 * 1. 选来源——拖一个文件夹 / zip 进来，或者点「选择文件夹」「选择 ZIP 压缩包」。
 *    后端只**看**不写，把找到的技能和同名冲突列出来。
 * 2. 确认——选作用域（全局 / 某个项目），逐条决定同名条目跳过还是覆盖，点
 *    「导入」。取消、按 Esc、关窗口都不写任何东西。
 *
 * 作用域一变就重新 inspect：同名冲突是按目标目录现算的，全局和每个项目各有
 * 一份判断。覆盖由后端先把旧版归档，不是删掉。
 *
 * 项目导入固定进项目的 `.kivai/skills`，不碰项目自带的 `.agents/skills`。
 */
export function SkillImportDialog({
  projects,
  onClose,
  onImported,
}: {
  /** 所有在建项目；导入目标里除了全局就是它们。 */
  projects: Project[];
  onClose: () => void;
  /** 已经成功落盘；调用方负责刷新列表、给提示并关掉这个窗口。 */
  onImported: (report: SkillImportReport) => void;
}) {
  const [source, setSource] = useState<string | null>(null);
  /** "" = 全局；其它是项目 id。 */
  const [target, setTarget] = useState("");
  const [inspection, setInspection] = useState<SkillImportInspection | null>(
    null,
  );
  /** 同名条目逐条的选择；没有键 = 跳过（默认）。 */
  const [overwrites, setOverwrites] = useState<Record<string, boolean>>({});
  const [inspecting, setInspecting] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [dragging, setDragging] = useState(false);

  // 拖拽事件和 Esc 监听只挂一次，最新状态从这里读，避免反复重挂漏掉事件。
  const targetRef = useRef(target);
  targetRef.current = target;
  const blockedRef = useRef(false);
  blockedRef.current = busy || inspecting;
  const request = useRef(0);

  function targetProjectId(scope: string): string | null {
    return scope === "" ? null : scope;
  }

  /** 看一个来源。只读；连点/切作用域时旧的返回丢掉。 */
  async function inspectSource(path: string, scope: string) {
    const seq = ++request.current;
    setInspecting(true);
    setError(null);
    try {
      const next = await api.inspectSkillImport({
        projectId: targetProjectId(scope),
        source: path,
      });
      if (seq !== request.current) return;
      setInspection(next);
      setOverwrites({});
    } catch (e) {
      if (seq !== request.current) return;
      setInspection(null);
      setError(errText(e));
    } finally {
      if (seq === request.current) setInspecting(false);
    }
  }

  async function chooseSource(path: string) {
    setSource(path);
    setInspection(null);
    setOverwrites({});
    setError(null);
    await inspectSource(path, targetRef.current);
  }

  async function chooseFolder() {
    setError(null);
    try {
      const picked = await open({
        directory: true,
        multiple: false,
        title: "选择技能文件夹",
      });
      if (typeof picked !== "string") return;
      await chooseSource(picked);
    } catch (e) {
      setError(errText(e));
    }
  }

  async function chooseZip() {
    setError(null);
    try {
      const picked = await open({
        multiple: false,
        title: "选择技能压缩包",
        filters: [{ name: "ZIP 压缩包", extensions: ["zip"] }],
      });
      if (typeof picked !== "string") return;
      await chooseSource(picked);
    } catch (e) {
      setError(errText(e));
    }
  }

  function changeTarget(next: string) {
    setTarget(next);
    setOverwrites({});
    if (source) void inspectSource(source, next);
  }

  function backToPick() {
    request.current += 1;
    setSource(null);
    setInspection(null);
    setOverwrites({});
    setError(null);
    setInspecting(false);
  }

  async function runImport() {
    if (!source || !inspection || inspecting) return;
    setBusy(true);
    setError(null);
    try {
      const report = await api.importSkills({
        projectId: targetProjectId(target),
        source,
        picks: inspection.items.map((item) => ({
          dirName: item.dirName,
          overwrite: overwrites[item.dirName] === true,
        })),
      });
      onImported(report);
    } catch (e) {
      setError(errText(e));
      setBusy(false);
    }
  }

  // 拖文件夹 / zip 进来。Windows 上网页拿不到 HTML5 drop 事件，只能用 Tauri 的；
  // 有别的对话框盖着时 Composer 会忽略这次 drop，不会收成附件。
  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | undefined;
    void getCurrentWebview()
      .onDragDropEvent((event) => {
        const payload = event.payload;
        if (payload.type === "enter" || payload.type === "over") {
          setDragging(true);
          return;
        }
        if (payload.type === "leave") {
          setDragging(false);
          return;
        }
        setDragging(false);
        if (blockedRef.current) return;
        if (payload.paths.length !== 1) {
          setError("一次只能拖入一个技能文件夹或一个 zip 压缩包。");
          return;
        }
        void chooseSource(payload.paths[0]);
      })
      .then((fn) => {
        if (alive) unlisten = fn;
        else fn();
      })
      .catch(() => {
        // 拿不到拖拽事件不影响别的入口：两个选择按钮照常
      });
    return () => {
      alive = false;
      unlisten?.();
    };
    // chooseSource 只读 ref 和 setter，不需要跟着重建
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape" && !blockedRef.current) onClose();
    }
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [onClose]);

  const items = inspection?.items ?? [];
  const conflicts = items.filter((item) => item.conflict).length;
  const willImport = items.filter(
    (item) => !item.conflict || overwrites[item.dirName] === true,
  ).length;

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div
        className="dialog-card flex max-h-full w-[620px] flex-col overflow-hidden rounded-lg border border-line bg-canvas shadow-2xl"
        data-surface="sheet"
      >
        <div className="flex items-center justify-between border-b border-line px-4 py-3">
          <div className="flex items-center gap-2">
            <SkillImportIcon className="h-4 w-4 text-accent" />
            <span className="font-semibold">导入技能</span>
          </div>
          <button
            onClick={onClose}
            disabled={busy}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-muted hover:bg-panel hover:text-ink disabled:cursor-not-allowed disabled:opacity-40"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-4">
          {source === null || inspection === null ? (
            <>
              <div
                onClick={() => {
                  if (!inspecting) void chooseFolder();
                }}
                className={`flex cursor-pointer flex-col items-center justify-center gap-2 rounded-lg border border-dashed px-4 py-10 text-center transition-colors ${
                  dragging
                    ? "border-accent bg-accent-soft"
                    : "border-line bg-panel/40 hover:border-accent/60"
                } ${inspecting ? "cursor-wait opacity-70" : ""}`}
              >
                <SkillImportIcon className="h-6 w-6 text-muted" />
                <span className="text-[13px] text-ink">
                  {inspecting ? "正在读取…" : "拖拽文件夹或 zip 到这里"}
                </span>
                <span className="text-[11px] text-muted">
                  {inspecting
                    ? "马上就好"
                    : "也可以点这里选文件夹，或使用下面的按钮"}
                </span>
              </div>

              <div className="flex items-center justify-center gap-2">
                <button
                  onClick={() => void chooseFolder()}
                  disabled={inspecting}
                  className="flex cursor-pointer items-center gap-1.5 rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-40"
                >
                  <FolderIcon className="h-3.5 w-3.5" />
                  选择文件夹
                </button>
                <button
                  onClick={() => void chooseZip()}
                  disabled={inspecting}
                  className="flex cursor-pointer items-center gap-1.5 rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-40"
                >
                  <SkillImportIcon className="h-3.5 w-3.5" />
                  选择 ZIP 压缩包
                </button>
              </div>

              <div className="rounded-md border border-line bg-panel/40 px-3 py-2.5">
                <div className="mb-1 text-[11px] font-medium text-ink">
                  文件要求
                </div>
                <ul className="list-disc space-y-1 pl-4 text-[11px] leading-relaxed text-muted">
                  <li>单条技能：文件夹根目录有 SKILL.md。</li>
                  <li>
                    多条技能：文件夹里每个技能一个子目录，各带一份 SKILL.md。
                  </li>
                  <li>
                    zip 解开后按同样的规则找；单个 .md 文件不能导入。
                  </li>
                  <li>
                    项目导入放进该项目的 <code>.kivai/skills</code>
                    ，不碰项目自带的 <code>.agents/skills</code>。
                  </li>
                  <li>导入的技能默认启用，归 Kivai 维护。</li>
                </ul>
              </div>
            </>
          ) : (
            <>
              <div className="flex items-center gap-2 rounded border border-line bg-panel/40 px-2.5 py-1.5">
                <FolderIcon className="h-3.5 w-3.5 shrink-0 text-muted" />
                <span
                  className="min-w-0 flex-1 truncate text-[12px] text-ink"
                  title={source}
                >
                  {source}
                </span>
                <button
                  onClick={backToPick}
                  disabled={busy}
                  className="shrink-0 cursor-pointer text-[11px] text-muted hover:text-accent disabled:cursor-not-allowed disabled:opacity-40"
                >
                  重新选择
                </button>
              </div>

              <div className="flex items-center gap-2">
                <label
                  htmlFor="skill-import-target"
                  className="shrink-0 text-[12px] text-muted"
                >
                  导入到
                </label>
                <select
                  id="skill-import-target"
                  value={target}
                  onChange={(e) => changeTarget(e.target.value)}
                  disabled={busy}
                  className="min-w-0 flex-1 cursor-pointer rounded border border-line bg-canvas px-2 py-1 text-[12px] text-ink outline-none focus:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                >
                  <option value="">全局技能</option>
                  {projects.map((project) => (
                    <option key={project.id} value={project.id}>
                      项目：{project.name}
                    </option>
                  ))}
                </select>
              </div>

              <div>
                <div className="mb-1.5 flex items-center justify-between text-[11px] text-muted">
                  <span>
                    能导入 {items.length} 条
                    {conflicts > 0 ? `，其中 ${conflicts} 条同名` : ""}
                  </span>
                  {inspecting && <span>正在按新作用域检查同名…</span>}
                </div>
                <div className="max-h-[260px] overflow-y-auto rounded-md border border-line">
                  <div className="divide-y divide-line">
                    {items.map((item) => {
                      const overwrite = overwrites[item.dirName] === true;
                      return (
                        <div
                          key={item.dirName}
                          className="flex items-start gap-3 px-3 py-2"
                        >
                          <div className="min-w-0 flex-1">
                            <div className="flex items-center gap-2">
                              <span className="truncate text-[13px] font-medium text-ink">
                                {item.name}
                              </span>
                              {item.name !== item.dirName && (
                                <span className="shrink-0 text-[10px] text-muted">
                                  {item.dirName}
                                </span>
                              )}
                            </div>
                            <div className="mt-0.5 line-clamp-2 text-[11px] leading-relaxed text-muted">
                              {item.description || "没有描述"}
                            </div>
                          </div>
                          {item.conflict ? (
                            <div className="flex shrink-0 items-center gap-2">
                              <span className="rounded bg-danger/5 px-1.5 py-0.5 text-[10px] text-danger">
                                同名
                              </span>
                              <div className="flex overflow-hidden rounded border border-line text-[11px]">
                                <button
                                  onClick={() =>
                                    setOverwrites((prev) => ({
                                      ...prev,
                                      [item.dirName]: false,
                                    }))
                                  }
                                  disabled={busy}
                                  className={`cursor-pointer px-2 py-0.5 disabled:cursor-not-allowed ${
                                    overwrite
                                      ? "text-muted hover:bg-hover"
                                      : "bg-accent-soft text-accent"
                                  }`}
                                >
                                  跳过
                                </button>
                                <button
                                  onClick={() =>
                                    setOverwrites((prev) => ({
                                      ...prev,
                                      [item.dirName]: true,
                                    }))
                                  }
                                  disabled={busy}
                                  className={`cursor-pointer border-l border-line px-2 py-0.5 disabled:cursor-not-allowed ${
                                    overwrite
                                      ? "bg-accent-soft text-accent"
                                      : "text-muted hover:bg-hover"
                                  }`}
                                >
                                  覆盖
                                </button>
                              </div>
                            </div>
                          ) : (
                            <span className="shrink-0 rounded bg-panel px-1.5 py-0.5 text-[10px] text-muted">
                              新增
                            </span>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </div>
                {inspection.ignored > 0 && (
                  <div className="mt-1.5 text-[11px] text-muted">
                    另有 {inspection.ignored} 项没有 SKILL.md
                    或目录名不合法，已忽略。
                  </div>
                )}
                {conflicts > 0 && (
                  <div className="mt-1.5 text-[11px] leading-relaxed text-muted">
                    同名的默认跳过；选「覆盖」会先把旧版放进归档，再写入新版。
                  </div>
                )}
              </div>
            </>
          )}

          {error && (
            <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
              {error}
            </div>
          )}
        </div>

        <div className="flex items-center justify-end gap-2 border-t border-line px-4 py-2.5">
          <button
            onClick={onClose}
            disabled={busy}
            className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-40"
          >
            取消
          </button>
          {inspection !== null && source !== null && (
            <button
              onClick={() => void runImport()}
              disabled={
                busy || inspecting || willImport === 0 || items.length === 0
              }
              className="flex cursor-pointer items-center gap-1.5 rounded border border-accent bg-accent-soft px-2.5 py-1 text-[12px] text-accent hover:opacity-80 disabled:cursor-not-allowed disabled:opacity-40"
            >
              <SkillImportIcon className="h-3.5 w-3.5" />
              {busy ? "正在导入…" : `导入 ${willImport} 条`}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
