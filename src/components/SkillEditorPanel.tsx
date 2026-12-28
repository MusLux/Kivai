import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { errText } from "../lib/ipc";
import { Markdown } from "./Markdown";
import { Notice, type NoticeData } from "./Notice";
import { PopMenu, PopMenuItem } from "./PopMenu";
import { skillOwnershipLabel, skillScopeLabel } from "../lib/skill-labels";
import type {
  SkillDetail,
  SkillDraftDetail,
  SkillHistoryEntry,
  SkillSaveFields,
} from "../types";
import {
  AnchorIcon,
  AnchorOffIcon,
  ArchiveIcon,
  CheckIcon,
  ChevronDown,
  ChevronLeft,
  HistoryIcon,
  LockIcon,
  LockOpenIcon,
  PencilIcon,
  SkillsIcon,
  SparkleIcon,
  SparkleOffIcon,
  TrashIcon,
  XIcon,
} from "./icons";

/** 和设置页同款的滑动开关：编辑器头部那个启用/停用。 */
function Switch({
  on,
  disabled,
  onChange,
  tip,
}: {
  on: boolean;
  disabled?: boolean;
  onChange: (on: boolean) => void;
  tip?: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={on}
      disabled={disabled}
      onClick={() => onChange(!on)}
      data-tip={tip}
      className={`relative h-4 w-7 shrink-0 cursor-pointer rounded-full border transition-colors disabled:cursor-not-allowed disabled:opacity-50 ${
        on ? "border-accent bg-accent" : "border-line bg-line/60"
      }`}
    >
      <span
        className={`absolute top-px h-3 w-3 rounded-full bg-white shadow transition-all ${
          on ? "left-[13px]" : "left-px"
        }`}
      />
    </button>
  );
}

/** 表单控件的统一外观；文本输入框和作用域下拉的按钮共用一套。 */
const INPUT_CLASS =
  "w-full rounded border border-line bg-transparent px-2.5 py-1.5 text-[12px] text-ink outline-none placeholder:text-muted/60 focus:border-accent disabled:cursor-not-allowed disabled:opacity-50";

/** 浮层的视口坐标。`top`/`bottom` 二选一：下面放不下时改成贴着按钮上沿。 */
interface PopPos {
  left: number;
  width: number;
  maxHeight: number;
  top?: number;
  bottom?: number;
}

/**
 * 作用域下拉框。
 *
 * 不用原生 `<select>`：它的弹层走系统样式，深色下是一块白底、浅色下
 * 又和界面不是同一个灰，和设置页 `ProviderSelect` 的判断同一条——系统弹层
 * 跟界面是两套风格（用户 2026-12-11 定）。
 *
 * 和 `ModelPicker` 一样把弹层挂在 `document.body`（portal + fixed）：
 * 编辑器内容区自己会滚，absolute 弹层会被滚动容器裁掉。位置按按钮的
 * `getBoundingClientRect()` 算，下面放不下且上面更宽裕时向上翻。
 */
function ScopeSelect({
  value,
  options,
  disabled,
  onChange,
}: {
  value: string;
  options: { value: string; label: string }[];
  disabled: boolean;
  onChange: (value: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const boxRef = useRef<HTMLDivElement>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<PopPos | null>(null);
  const current = options.find((option) => option.value === value);

  const updatePosition = useCallback(() => {
    const btn = btnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const margin = 8;
    const gap = 4;
    const width = Math.min(
      Math.max(rect.width, 160),
      window.innerWidth - margin * 2,
    );
    const left = Math.min(
      Math.max(rect.left, margin),
      Math.max(margin, window.innerWidth - width - margin),
    );
    const below = window.innerHeight - rect.bottom - gap - margin;
    const above = rect.top - gap - margin;
    // 下面放不下、上面更宽裕时才往上翻；否则保持向下，只是矮一点。
    const flip = below < 120 && above > below;
    const maxHeight = Math.max(80, Math.min(flip ? above : below, 320));
    const next: PopPos = flip
      ? { left, width, maxHeight, bottom: window.innerHeight - rect.top + gap }
      : { left, width, maxHeight, top: rect.bottom + gap };
    setPos((prev) =>
      prev &&
      prev.left === next.left &&
      prev.width === next.width &&
      prev.maxHeight === next.maxHeight &&
      prev.top === next.top &&
      prev.bottom === next.bottom
        ? prev
        : next,
    );
  }, []);

  useLayoutEffect(() => {
    if (!open) {
      setPos(null);
      return;
    }
    updatePosition();
    window.addEventListener("resize", updatePosition);
    window.addEventListener("scroll", updatePosition, true);
    return () => {
      window.removeEventListener("resize", updatePosition);
      window.removeEventListener("scroll", updatePosition, true);
    };
  }, [open, updatePosition]);

  useEffect(() => {
    if (!open) return;
    function onDown(e: MouseEvent) {
      const target = e.target as Node;
      if (!boxRef.current?.contains(target) && !popRef.current?.contains(target)) {
        setOpen(false);
      }
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  return (
    <div className="relative" ref={boxRef}>
      <button
        ref={btnRef}
        type="button"
        disabled={disabled}
        onClick={() => setOpen((o) => !o)}
        aria-haspopup="listbox"
        aria-expanded={open}
        className={`${INPUT_CLASS} flex cursor-pointer items-center gap-2 text-left disabled:cursor-not-allowed disabled:opacity-50`}
      >
        <span className="min-w-0 flex-1 truncate">{current?.label ?? ""}</span>
        <ChevronDown className="h-3 w-3 shrink-0 text-muted" />
      </button>

      {open &&
        pos &&
        createPortal(
          <div
            ref={popRef}
            className="fixed z-50 overflow-y-auto"
            style={{
              left: pos.left,
              top: pos.top,
              bottom: pos.bottom,
              width: pos.width,
              maxHeight: pos.maxHeight,
            }}
          >
            <PopMenu onClose={() => setOpen(false)} label="作用域">
              {options.map((option) => (
                <PopMenuItem
                  key={option.value}
                  checked={option.value === value}
                  onClick={() => {
                    setOpen(false);
                    if (option.value !== value) onChange(option.value);
                  }}
                >
                  {option.label}
                </PopMenuItem>
              ))}
            </PopMenu>
          </div>,
          document.body,
        )}
    </div>
  );
}

/** 描述上限（2026-12-25 用户定：200 字）。提示词索引另截前 50 字，与这里无关。 */
const MAX_DESCRIPTION = 200;
/** 和 Rust 侧 `skills::MAX_DRAFT_BYTES` / 模型读取上限保持一致。 */
const MAX_BODY_BYTES = 64 * 1024;

function utf8Bytes(text: string): number {
  return new TextEncoder().encode(text).length;
}

function sizeLabel(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  return `${(bytes / 1024).toFixed(1)} KB`;
}

/**
 * 历史快照存的是整份 SKILL.md（带 YAML frontmatter），渲染预览时把头部剥掉。
 * 判定和 Rust 侧 `skills::split_frontmatter` 一致：第一行是 `---`、且后面有闭合
 * 行；没闭合就整份当正文。
 */
function stripFrontmatter(text: string): string {
  const clean = text.charCodeAt(0) === 0xfeff ? text.slice(1) : text;
  const lines = clean.split(/\r?\n/);
  if (lines[0]?.trim() !== "---") return clean;
  const end = lines.findIndex((line, i) => i > 0 && line.trim() === "---");
  if (end === -1) return clean;
  return lines.slice(end + 1).join("\n");
}

/**
 * 主区里的技能编辑器。和子 Agent 设置面板同一套：盖在对话上面，切走不保存。
 *
 * 两种状态：**编辑**（名字、作用域、描述、正文都能改）、**审核草稿**（同样
 * 全字段可改，另有采纳/弃用）。名字就是目录名，作用域在保存时落盘：项目技能
 * 只能移到全局，全局技能可以移到任意在建项目。项目自带的 `.agents` 技能/草稿
 * 名字和作用域始终只读（托管只放开内容）。采纳之后自动转成编辑态。
 *
 * 「新建」入口由用户 2026-12-11 定，放在技能左栏导入图标旁的 `＋`：同一套表单，
 * 默认落在当前项目，保存即成为真技能（不经过草稿）；头部没有归档和历史版本。
 *
 * 正文就是 Markdown，不做富文本——技能是给模型读的资料，格式越朴素越好。
 *
 * 正式技能打开时是**阅读态**，和左栏「归档技能」的预览同一套排版：描述一段灰字、
 * 正文用 Markdown 渲染。点头部的「编辑」才展开表单；草稿审核直接进编辑态。
 * 编辑态的「取消」退回阅读态并丢掉未保存改动。真正关掉面板只走头部返回——
 * 底部按钮组里没有单独的 ×（和返回重复，用户 2026-12-11 定删掉）。
 */
export function SkillEditorPanel({
  target,
  draft,
  projectId,
  projects,
  projectName,
  onSave,
  onSaveDraft,
  onSetFlags,
  onSetManaged,
  onSetEnabled,
  onListHistory,
  onReadHistory,
  onRestoreHistory,
  onAcceptDraft,
  onDiscardDraft,
  onArchive,
  onCancel,
  notice,
  onDismissNotice,
  creating = false,
  defaultProjectId = null,
  onCreate,
}: {
  /** 正在编辑的技能；`null` = 不在编辑态。 */
  target: SkillDetail | null;
  /** 正在审核的草稿；`null` = 不在审核态。 */
  draft: SkillDraftDetail | null;
  /** 正在编辑的技能/草稿所属项目；全局为 `null`。 */
  projectId: string | null;
  /** 可以移过去的在建项目（全局技能换作用域时用）。 */
  projects: { id: string; name: string }[];
  /** 正在编辑的技能所属项目名；项目技能显示成「项目 · 项目名」，全局为 null。 */
  projectName: string | null;
  /** 保存技能；名字/作用域变了也会一起落盘。 */
  onSave: (fields: SkillSaveFields) => Promise<void>;
  /** 保存草稿（不采纳），内容和身份都按当前表单落盘。 */
  onSaveDraft: (fields: SkillSaveFields) => Promise<void>;
  /** 固定（技能维护不碰）/ 锁定（模型不能改）。 */
  onSetFlags: (pinned: boolean, locked: boolean) => Promise<void>;
  /** 项目自带技能逐条交给 Kivai 维护 / 收回。 */
  onSetManaged: (managed: boolean) => Promise<void>;
  /** 打开 / 关掉这条技能（只对托管技能出现）。 */
  onSetEnabled: (enabled: boolean) => Promise<void>;
  /** 列这条技能的历史版本，从新到旧。 */
  onListHistory: () => Promise<SkillHistoryEntry[]>;
  onReadHistory: (file: string) => Promise<string>;
  /** 恢复到某一版；返回恢复后的完整技能。 */
  onRestoreHistory: (file: string) => Promise<SkillDetail>;
  /** 采纳草稿；`dirty` 为真时后端会先按表单保存再采纳。 */
  onAcceptDraft: (fields: SkillSaveFields, dirty: boolean) => Promise<void>;
  onDiscardDraft: () => Promise<void>;
  /** 归档：移到 `.archive/`，不删文件。确认框在编辑器里。 */
  onArchive: () => Promise<void>;
  onCancel: () => void;
  /** 保存/托管/恢复这些动作的回执，显示在技能编辑器里。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
  /** 新建页（用户 2026-12-11 定）：没有 target/draft，表单从空白开始。 */
  creating?: boolean;
  /** 新建页的默认作用域：项目 id；`null` = 全局。 */
  defaultProjectId?: string | null;
  /** 新建页保存：直接建成真技能（同一套作用域校验）。 */
  onCreate?: (fields: SkillSaveFields) => Promise<void>;
}) {
  const identity = creating
    ? `new:${defaultProjectId ?? "global"}`
    : draft
      ? `draft:${projectId ?? "global"}:${draft.origin}:${draft.dirName}`
      : target
        ? `skill:${projectId ?? "global"}:${target.origin}:${target.dirName}`
        : "";

  // 新建页的默认作用域：项目必须在可选清单里，否则退回全局（项目可能已归档）。
  const createScope =
    defaultProjectId && projects.some((p) => p.id === defaultProjectId)
      ? `project:${defaultProjectId}`
      : "global";

  // 面板按技能 key 重挂，初值直接取自 props：第一帧就能看到内容，不用等 effect。
  const initial = creating ? null : draft ?? target;
  const initialScope = creating
    ? createScope
    : initial?.scope === "project"
      ? `project:${projectId ?? ""}`
      : "global";
  const [name, setName] = useState(initial?.dirName ?? "");
  const [scopeValue, setScopeValue] = useState(initialScope);
  const [description, setDescription] = useState(initial?.description ?? "");
  const [body, setBody] = useState(initial?.body ?? "");
  const [busy, setBusy] = useState(false);
  const [flagBusy, setFlagBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 上一次成功保存时的内容，用来判断有没有改动。 */
  const baseline = useRef({
    name: initial?.dirName ?? "",
    scope: initialScope,
    description: initial?.description ?? "",
    body: initial?.body ?? "",
  });

  const [historyOpen, setHistoryOpen] = useState(false);
  const [history, setHistory] = useState<SkillHistoryEntry[]>([]);
  const [historyFile, setHistoryFile] = useState<string | null>(null);
  const [historyText, setHistoryText] = useState("");
  const [historyBusy, setHistoryBusy] = useState(false);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [confirmRestore, setConfirmRestore] = useState(false);
  const [restoring, setRestoring] = useState(false);
  const [confirmArchive, setConfirmArchive] = useState(false);
  const [archiveBusy, setArchiveBusy] = useState(false);
  const [archiveError, setArchiveError] = useState<string | null>(null);
  /** 阅读态还是编辑态：正式技能默认阅读，草稿直接进编辑。 */
  const [editing, setEditing] = useState(draft !== null);

  // 换了一条技能时，把表单重置成那一份。用 identity 而不是对象引用：App
  // 每次刷新都新建对象，引用每次都变，会把正在输入的内容冲掉。
  useEffect(() => {
    const source = creating ? null : draft ?? target;
    setDescription(source?.description ?? "");
    setBody(source?.body ?? "");
    setName(source?.dirName ?? "");
    const scope = creating
      ? createScope
      : source?.scope === "project"
        ? `project:${projectId ?? ""}`
        : "global";
    setScopeValue(scope);
    baseline.current = {
      name: source?.dirName ?? "",
      scope,
      description: source?.description ?? "",
      body: source?.body ?? "",
    };
    setError(null);
    // 换了技能就把历史弹层收掉，别让它继续显示上一条的版本。
    setHistoryOpen(false);
    setHistory([]);
    setHistoryFile(null);
    setHistoryText("");
    setHistoryError(null);
    setConfirmRestore(false);
    setConfirmArchive(false);
    setArchiveError(null);
    // 换了一条技能就回到它的默认状态：草稿/新建进编辑，正式技能进阅读。
    setEditing(creating || draft !== null);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [identity]);

  if (!target && !draft && !creating) return null;

  const source = draft ?? target;
  // 项目自带（.agents）技能默认只读；用户逐条允许 Kivai 维护之后才能编辑内容。
  const externalReadonly =
    target !== null && target.origin === "agents" && !target.managed;
  // 外部技能/草稿的名字和作用域始终只读——托管也不放开换位置。
  const identityReadonly = source?.origin === "agents";
  // 草稿内容现在也能改；旧的外部草稿仍然整页只读。
  const readonly = draft !== null ? identityReadonly : externalReadonly;
  /** 头部「编辑」按钮只在能改的正式技能阅读态出现。 */
  const canEdit = target !== null && draft === null && !externalReadonly;
  /** 阅读态：正式技能默认就是它；新建页永远是编辑态。 */
  const reading = !creating && draft === null && (!editing || externalReadonly);
  const descLength = [...description].length;
  const descriptionOver = descLength > MAX_DESCRIPTION;
  /** 已有的超长描述没改就放行：只有新建或真的改了描述才按上限卡。 */
  const descriptionChanged = description !== baseline.current.description;
  const bodyBytes = utf8Bytes(body);
  const bodyTooLarge = bodyBytes > MAX_BODY_BYTES;
  const canSave =
    !busy &&
    !readonly &&
    name.trim().length > 0 &&
    (!descriptionOver || !descriptionChanged) &&
    !bodyTooLarge;
  /** 保存被什么挡住：底条要把原因写出来，别只把按钮置灰。 */
  const blockers: string[] = [];
  if (name.trim().length === 0) blockers.push("名字不能为空");
  if (descriptionOver && descriptionChanged) {
    blockers.push(
      `描述超过 ${MAX_DESCRIPTION} 字（现在 ${descLength} 字），改短后才能保存`,
    );
  }
  if (bodyTooLarge) {
    blockers.push(
      `正文超过 ${sizeLabel(MAX_BODY_BYTES)}（现在 ${sizeLabel(bodyBytes)}），改短后才能保存`,
    );
  }
  const dirty =
    name.trim() !== baseline.current.name ||
    scopeValue !== baseline.current.scope ||
    description !== baseline.current.description ||
    body !== baseline.current.body;

  /** 当前表单提交出去的那一份：名字、作用域、目标项目都在这里定。 */
  function fields(): SkillSaveFields {
    const scope = scopeValue === "global" ? "global" : "project";
    return {
      name: name.trim(),
      description,
      body,
      scope,
      projectId:
        scope === "global"
          ? null
          : scopeValue.slice("project:".length) || null,
    };
  }

  async function submitSave(kind: "skill" | "draft") {
    if (!canSave) return;
    setBusy(true);
    setError(null);
    try {
      const payload = fields();
      if (kind === "draft") {
        await onSaveDraft(payload);
      } else if (creating) {
        if (!onCreate) throw new Error("新建技能的入口没接上。");
        await onCreate(payload);
      } else {
        await onSave(payload);
      }
      baseline.current = {
        name: payload.name,
        scope: scopeValue,
        description,
        body,
      };
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function accept() {
    if (busy || readonly) return;
    setBusy(true);
    setError(null);
    try {
      await onAcceptDraft(fields(), dirty);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function discard() {
    if (busy) return;
    setBusy(true);
    setError(null);
    try {
      await onDiscardDraft();
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function selectHistory(file: string) {
    setHistoryFile(file);
    setConfirmRestore(false);
    setHistoryError(null);
    setHistoryBusy(true);
    try {
      setHistoryText(await onReadHistory(file));
    } catch (e) {
      setHistoryText("");
      setHistoryError(errText(e));
    } finally {
      setHistoryBusy(false);
    }
  }

  async function openHistory() {
    setHistoryOpen(true);
    setHistory([]);
    setHistoryFile(null);
    setHistoryText("");
    setHistoryError(null);
    setConfirmRestore(false);
    setHistoryBusy(true);
    try {
      const list = await onListHistory();
      setHistory(list);
      if (list.length > 0) {
        // 列表拉回来就顺手预览最新一版，省得用户先点一下才看得到内容。
        await selectHistory(list[0].file);
      } else {
        setHistoryBusy(false);
      }
    } catch (e) {
      setHistoryBusy(false);
      setHistoryError(errText(e));
    }
  }

  async function restore() {
    if (!historyFile) return;
    setRestoring(true);
    setHistoryError(null);
    try {
      const saved = await onRestoreHistory(historyFile);
      // 身份（来源 + 目录名）没变，上面那个按 identity 重置的 effect 不会触发，
      // 所以这里直接把表单换成恢复后的内容。
      setDescription(saved.description);
      setBody(saved.body);
      baseline.current = {
        ...baseline.current,
        description: saved.description,
        body: saved.body,
      };
      setError(null);
      setHistoryOpen(false);
      setConfirmRestore(false);
    } catch (e) {
      setHistoryError(errText(e));
    } finally {
      setRestoring(false);
    }
  }

  /** 固定/锁定只对正式技能有用：草稿还没成为技能，没有状态文件可写。 */
  async function toggleFlag(key: "pinned" | "locked") {
    if (!target || draft || flagBusy || externalReadonly) return;
    setFlagBusy(true);
    setError(null);
    try {
      await onSetFlags(
        key === "pinned" ? !target.pinned : target.pinned,
        key === "locked" ? !target.locked : target.locked,
      );
    } catch (e) {
      setError(errText(e));
    } finally {
      setFlagBusy(false);
    }
  }

  /** 只对项目自带技能出现：交给 Kivai 维护之后，编辑器和自动维护才会碰它。 */
  async function toggleManaged() {
    if (!target || draft || flagBusy) return;
    setFlagBusy(true);
    setError(null);
    try {
      await onSetManaged(!target.managed);
    } catch (e) {
      setError(errText(e));
    } finally {
      setFlagBusy(false);
    }
  }

  /** 头部开关：停用后模型立刻看不到它，但文件、状态和使用记录都还在。 */
  async function toggleEnabled(on: boolean) {
    if (!target || draft || flagBusy) return;
    setFlagBusy(true);
    setError(null);
    try {
      await onSetEnabled(on);
    } catch (e) {
      setError(errText(e));
    } finally {
      setFlagBusy(false);
    }
  }

  /** 编辑态的「取消」：丢掉未保存改动，退回阅读态（真正关面板走头部返回）。 */
  function cancelEdit() {
    const base = baseline.current;
    setName(base.name);
    setScopeValue(base.scope);
    setDescription(base.description);
    setBody(base.body);
    setError(null);
    setEditing(false);
  }

  /** 归档：整个目录移进 `.archive/`，不删。成功后 App 会关掉这一屏。 */
  async function archive() {
    setArchiveBusy(true);
    setArchiveError(null);
    try {
      await onArchive();
    } catch (e) {
      setArchiveError(errText(e));
      setArchiveBusy(false);
    }
  }

  const title =
    name.trim() || (creating ? "新建技能" : source?.name ?? "");
  const scopedProjectId =
    scopeValue === "global"
      ? null
      : scopeValue.slice("project:".length) || null;
  const scopeText = creating
    ? skillScopeLabel(
        scopedProjectId ? "project" : "global",
        projects.find((project) => project.id === scopedProjectId)?.name ?? null,
      )
    : source
      ? skillScopeLabel(source.scope, projectName)
      : "";
  const ownershipText =
    source && source.scope === "project" ? skillOwnershipLabel(source.origin) : "";

  // 作用域下拉的可选值：项目技能只能去全局；全局技能可以选任意在建项目。
  const scopeOptions: { value: string; label: string }[] = [];
  if (source?.scope === "project") {
    if (projectId) {
      scopeOptions.push({
        value: `project:${projectId}`,
        label: `项目 · ${projectName ?? "当前项目"}`,
      });
    }
    scopeOptions.push({ value: "global", label: "全局" });
  } else {
    scopeOptions.push({ value: "global", label: "全局" });
    for (const project of projects) {
      scopeOptions.push({
        value: `project:${project.id}`,
        label: `项目 · ${project.name}`,
      });
    }
  }

  const input = INPUT_CLASS;
  const label = "mb-1 block text-[11px] text-muted";
  const descLeft = MAX_DESCRIPTION - descLength;

  return (
    // 整屏盖在主区画布里面，不能再铺一层画布：两层半透明白底叠起来会把
    // 背景图闷死，和会话界面不一致（用户 2026-12-11 定）。没有外观时
    // `bg-canvas` 仍是实色。
    <div className="absolute inset-0 z-30 flex flex-col bg-canvas" data-surface="none">
      <header className="flex items-center gap-3 border-b border-line/50 px-5 py-2.5">
        <button
          onClick={onCancel}
          className="flex shrink-0 cursor-pointer items-center gap-1 rounded-md border border-line px-2 py-1 text-[12px] text-muted hover:border-accent hover:text-accent"
        >
          <ChevronLeft className="h-3.5 w-3.5" />
          技能
        </button>
        <SkillsIcon className="h-4 w-4 shrink-0 text-accent" />
        {/* 名字和开关放在同一个左对齐的簇里：开关紧贴名字右侧，不像右边那排
            操作图标一样被 `flex-1` 推到行尾（用户 2026-11-23 定）。 */}
        <div className="flex min-w-0 flex-1 items-center gap-2">
          <span className="min-w-0 truncate text-[13px] font-medium">
            {title}
          </span>
          {/* 启用 / 停用只给托管技能：未托管的 `.agents` 技能没有状态文件，
              也就没有「停用」这回事（用户 2026-11-23 定）。 */}
          {target && !draft && target.managed && (
            <Switch
              on={target.enabled}
              disabled={flagBusy}
              onChange={(on) => void toggleEnabled(on)}
              tip={
                target.enabled
                  ? "已启用 · 关掉后模型看不到它，文件还在"
                  : "已停用 · 模型看不到它；打开就恢复"
              }
            />
          )}
        </div>
        {canEdit && !editing && (
          <button
            onClick={() => setEditing(true)}
            aria-label="编辑"
            className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink"
            data-tip="编辑：改名字、描述和正文"
          >
            <PencilIcon className="h-3.5 w-3.5" />
          </button>
        )}
        {target && !draft && target.origin === "agents" && (
          <button
            onClick={() => void toggleManaged()}
            disabled={flagBusy}
            aria-label={target.managed ? "收回 Kivai 维护" : "允许 Kivai 维护"}
            className={`flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded hover:bg-hover disabled:cursor-not-allowed disabled:opacity-50 ${
              target.managed ? "text-accent" : "text-muted hover:text-ink"
            }`}
            data-tip={target.managed ? "已托管 · 点一下收回" : "允许 Kivai 维护"}
          >
            {target.managed ? (
              <SparkleIcon className="h-3.5 w-3.5" />
            ) : (
              <SparkleOffIcon className="h-3.5 w-3.5" />
            )}
          </button>
        )}
        {target && !draft && !externalReadonly && (
          <button
            onClick={() => {
              setArchiveError(null);
              setConfirmArchive(true);
            }}
            aria-label="归档"
            className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink"
            data-tip="归档：移进 .archive，不删文件"
          >
            <ArchiveIcon className="h-3.5 w-3.5" />
          </button>
        )}
        {target && !draft && !externalReadonly && (
          <button
            onClick={() => void openHistory()}
            aria-label="历史版本"
            className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink"
            data-tip="历史版本"
          >
            <HistoryIcon className="h-3.5 w-3.5" />
          </button>
        )}
        {target && !draft && !externalReadonly && (
          <>
            <button
              onClick={() => void toggleFlag("pinned")}
              disabled={flagBusy}
              aria-label={target.pinned ? "取消固定" : "固定"}
              className={`flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded hover:bg-hover disabled:cursor-not-allowed disabled:opacity-50 ${
                target.pinned ? "text-accent" : "text-muted hover:text-ink"
              }`}
              data-tip={target.pinned ? "已固定 · 点一下取消" : "固定：不标过期、不归档"}
            >
              {target.pinned ? (
                <AnchorIcon className="h-3.5 w-3.5" />
              ) : (
                <AnchorOffIcon className="h-3.5 w-3.5" />
              )}
            </button>
            <button
              onClick={() => void toggleFlag("locked")}
              disabled={flagBusy}
              aria-label={target.locked ? "取消锁定" : "锁定"}
              className={`flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded hover:bg-hover disabled:cursor-not-allowed disabled:opacity-50 ${
                target.locked ? "text-accent" : "text-muted hover:text-ink"
              }`}
              data-tip={target.locked ? "已锁定 · 点一下解除" : "锁定：模型不能修改"}
            >
              {target.locked ? (
                <LockIcon className="h-3.5 w-3.5" />
              ) : (
                <LockOpenIcon className="h-3.5 w-3.5" />
              )}
            </button>
          </>
        )}
        <span className="max-w-[40%] shrink-0 truncate rounded bg-line/40 px-1.5 py-px text-[11px] text-muted">
          {scopeText}
          {ownershipText ? ` · ${ownershipText}` : ""}
          {target?.shadowed ? " · 被覆盖" : ""}
          {target?.ambiguous ? " · 同名冲突" : ""}
        </span>
      </header>

      {notice && (
        <div className="shrink-0 px-5 pt-2.5">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {/* 表单态内容框跟内容走，底条紧跟表单；内容多时才封顶到可用高度、
          框内滚动。阅读态没有底条，正文区照旧占满（用户 2026-12-11 定）。 */}
      <div
        className={
          reading ? "min-h-0 flex-1 overflow-y-auto" : "min-h-0 overflow-y-auto"
        }
      >
        <div className="mx-auto w-full max-w-3xl px-6 py-5">
          {draft && (
            <div className="mb-4 rounded-lg border border-accent/40 bg-accent-soft px-3 py-2.5 text-[12px] leading-relaxed">
              <div className="font-medium text-ink">
                待审核草稿{draft.source ? ` · 来自 ${draft.source}` : ""}
              </div>
              <div className="mt-0.5 text-muted">
                {draft.createdAt}
                {draft.targetExists
                  ? " · 采纳会覆盖同名技能，旧版进 .archive"
                  : " · 采纳后成为正式技能，可以继续编辑"}
              </div>
            </div>
          )}

          {target && !draft && target.origin === "agents" && !target.managed && (
            <div className="mb-4 rounded-lg border border-line bg-hover px-3 py-2.5 text-[12px] leading-relaxed text-muted">
              这是外部技能（.agents），Kivai 默认不维护、也不改它。
              需要让 Kivai 维护、自动更新或在这里编辑时，点右上角的托管图标。
            </div>
          )}

          {target && !draft && target.managed && !target.enabled && (
            <div className="mb-4 rounded-lg border border-line bg-hover px-3 py-2.5 text-[12px] leading-relaxed text-muted">
              这条技能已停用：不进提示词索引，模型也读不到。文件还在原位，
              打开名字旁边的开关就能恢复。
            </div>
          )}

          {target?.ambiguous && (
            <div className="mb-4 rounded-lg border border-danger/40 bg-danger/5 px-3 py-2.5 text-[12px] leading-relaxed text-danger">
              同层有另一条同名技能，内容还不一样。模型现在**读不到**这一条——
              需要把其中一条的目录名改掉，或者归档掉一条。
            </div>
          )}
          {target?.shadowed && (
            <div className="mb-4 rounded-lg border border-line bg-hover px-3 py-2.5 text-[12px] leading-relaxed text-muted">
              项目里有同名技能，模型优先用项目里那条，这一条暂时不生效。改它不会
              影响正在生效的那条。
            </div>
          )}

          {error && (
            <div className="mb-4 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
              {error}
            </div>
          )}

          {reading ? (
            <>
              {description.trim() !== "" && (
                <p className="mb-4 selectable text-[12px] leading-relaxed text-muted">
                  {description}
                </p>
              )}
              {body.trim() !== "" ? (
                <div className="selectable">
                  <Markdown text={body} />
                </div>
              ) : (
                <div className="text-[12px] text-muted">这条技能还没有正文。</div>
              )}
            </>
          ) : (
            <>
              <div className="grid grid-cols-[1fr_220px] gap-4">
                <div>
                  <label className={label}>名字</label>
                  <input
                    value={name}
                    onChange={(e) => setName(e.target.value)}
                    className={input}
                    disabled={busy || readonly || identityReadonly}
                  />
                  <div className="mt-1 text-[10px] text-muted">
                    {identityReadonly
                      ? "外部技能（.agents）名字固定，不能改。"
                      : creating
                        ? "名字同时是目录名；同一作用域下不能和已有技能重名。"
                        : "名字同时是目录名，保存时一起改。"}
                  </div>
                </div>
                <div>
                  <label className={label}>作用域</label>
                  {/* 下拉弹层自带 Kivai 主题，深色下不会跳出系统白底（用户 2026-12-11 定）。 */}
                  <ScopeSelect
                    value={scopeValue}
                    options={scopeOptions}
                    disabled={busy || readonly || identityReadonly}
                    onChange={setScopeValue}
                  />
                  <div className="mt-1 text-[10px] text-muted">
                    {identityReadonly
                      ? "外部技能（.agents）作用域固定，不能改。"
                      : creating
                        ? "项目技能落在该项目的 .kivai/skills；全局技能所有项目共用。"
                        : source?.scope === "project"
                          ? "项目技能只能移到全局。"
                          : "全局技能可以移到任意在建项目。"}
                  </div>
                </div>
              </div>

              <div className="mt-4">
                <div className="mb-1 flex items-baseline justify-between">
                  <label className={`${label} mb-0`}>描述</label>
                  <span
                    className={`text-[10px] ${
                      descLeft < 0 ? "text-danger" : "text-muted"
                    }`}
                  >
                    {[...description].length}/{MAX_DESCRIPTION}
                  </span>
                </div>
                <input
                  value={description}
                  onChange={(e) => setDescription(e.target.value)}
                  placeholder="一句话说清它干什么。这一行会进模型的技能索引。"
                  className={input}
                  disabled={busy || readonly}
                />
                {descriptionOver && !descriptionChanged && (
                  <div className="mt-1 text-[10px] text-muted">
                    原描述超过 {MAX_DESCRIPTION} 字：不改描述时可以原样保存；改了描述之后要压到{" "}
                    {MAX_DESCRIPTION} 字以内。提示词索引只显示前 50 字。
                  </div>
                )}
              </div>

              <div className="mt-4">
                <div className="mb-1 flex items-baseline justify-between">
                  <label className={`${label} mb-0`}>正文（Markdown）</label>
                  <span
                    className={`text-[10px] ${
                      bodyTooLarge ? "text-danger" : "text-muted"
                    }`}
                  >
                    {sizeLabel(bodyBytes)} / {sizeLabel(MAX_BODY_BYTES)}
                  </span>
                </div>
                <textarea
                  value={body}
                  onChange={(e) => setBody(e.target.value)}
                  rows={18}
                  spellCheck={false}
                  className={`${input} resize-y font-mono text-[12px] leading-relaxed`}
                  disabled={busy || readonly}
                />
                <div className="mt-1 text-[10px] text-muted">
                  正文只在模型用 `kivai_skill` 读取时才进来，不占每一轮的提示词。
                  技能是**资料**，不能改权限档、确认规则或工具范围。
                </div>
                {bodyTooLarge && (
                  <div className="mt-1 text-[10px] text-danger">
                    正文超过 64 KB，保存不了；模型读取也只给前 64 KB。
                  </div>
                )}
              </div>

              {(() => {
                const support = (draft ?? target)?.support ?? [];
                if (support.length === 0) return null;
                return (
                  <div className="mt-4 rounded-lg border border-line/60 p-3">
                    <div className="mb-1.5 text-[12px] font-medium">
                      附带文件 · {support.length}
                    </div>
                    <div className="max-h-40 overflow-y-auto">
                      {support.map((f) => (
                        <div
                          key={f.path}
                          className="truncate py-0.5 font-mono text-[11px] text-muted"
                          data-tip={f.path}
                        >
                          {f.path}
                        </div>
                      ))}
                    </div>
                    <div className="mt-1.5 text-[10px] text-muted">
                      只读：这些是手工放进 `references/`、`templates/`、`assets/` 的
                      文件，模型读技能时会看到清单。
                    </div>
                  </div>
                );
              })()}
            </>
          )}
        </div>
      </div>

      {!reading && (
        <footer className="border-t border-line/50">
          {/* 操作条和正文用同一套居中内容列，按钮右边缘和表单右边缘对齐
              （用户 2026-12-11 定）；分隔线本身仍横贯全宽。 */}
          <div className="mx-auto flex w-full max-w-3xl items-center gap-2 px-6 py-2.5">
            {!readonly &&
              (dirty && blockers.length > 0 ? (
                <span className="min-w-0 text-[11px] leading-snug text-danger">
                  {blockers.join("；")}
                </span>
              ) : (
                dirty && (
                  <span className="text-[10px] text-muted">有未保存的改动</span>
                )
              ))}
            {/* 操作按钮一律靠右，保存这类主操作在组内最右（用户 2026-12-11 定）。
                关掉编辑器的 × 已删：头部「‹ 技能」返回就是关闭入口，不再重复一遍。 */}
            <div className="ml-auto flex items-center gap-2">
              {draft && (
                <button
                  onClick={() => void discard()}
                  disabled={busy}
                  className="flex cursor-pointer items-center gap-1.5 rounded border border-line px-3 py-1.5 text-[12px] text-muted hover:border-danger hover:text-danger disabled:opacity-50"
                >
                  <TrashIcon className="h-3.5 w-3.5" />
                  弃用
                </button>
              )}
              {/* 草稿页没有「取消」：草稿只有采纳/弃用两个结局，不处理就点头部返回，
                  草稿原样留在左栏（用户 2026-12-11 定）。 */}
              {!draft && (
                <button
                  onClick={creating ? onCancel : cancelEdit}
                  disabled={busy}
                  className="cursor-pointer rounded px-3 py-1.5 text-[12px] text-muted hover:text-ink"
                  data-tip={
                    creating ? "关掉编辑器" : "退回阅读态，丢掉未保存的改动"
                  }
                >
                  取消
                </button>
              )}
              {draft ? (
                <>
                  <button
                    onClick={() => void submitSave("draft")}
                    disabled={!canSave || !dirty}
                    className="cursor-pointer rounded border border-line px-3.5 py-1.5 text-[12px] font-medium text-ink hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    {busy ? "保存中…" : "保存草稿"}
                  </button>
                  <button
                    onClick={() => void accept()}
                    disabled={busy || readonly}
                    className="flex cursor-pointer items-center gap-1.5 rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    <CheckIcon className="h-3.5 w-3.5" />
                    {busy ? "处理中…" : "采纳"}
                  </button>
                </>
              ) : (
                <button
                  onClick={() => void submitSave("skill")}
                  disabled={!canSave || !dirty}
                  className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  {busy
                    ? creating
                      ? "创建中…"
                      : "保存中…"
                    : creating
                      ? "创建技能"
                      : "保存"}
                </button>
              )}
            </div>
          </div>
        </footer>
      )}

      {/* 历史版本：左边选一份，右边看原文，确认后恢复。恢复前当前版本会先进
          历史（Rust 侧 `restore_history` 做的），所以这一步本身也可回退。 */}
      {historyOpen && (
        <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
          <div className="dialog-card flex h-[68vh] w-[760px] max-w-full flex-col rounded-lg border border-line bg-canvas shadow-2xl">
            <div className="flex items-center justify-between border-b border-line px-4 py-3">
              <span className="min-w-0 truncate font-semibold">
                历史版本 · {title}
              </span>
              <button
                onClick={() => setHistoryOpen(false)}
                className="shrink-0 cursor-pointer text-muted hover:text-ink"
                aria-label="关闭"
              >
                <XIcon className="h-4 w-4" />
              </button>
            </div>

            <div className="flex min-h-0 flex-1">
              <div className="w-52 shrink-0 overflow-y-auto border-r border-line/60 p-2">
                {history.length === 0 ? (
                  <div className="px-1 py-1 text-[11px] leading-relaxed text-muted">
                    {historyBusy
                      ? "读取中…"
                      : "还没有历史版本。保存过一次之后，旧版会出现在这里。"}
                  </div>
                ) : (
                  history.map((entry) => (
                    <button
                      key={entry.file}
                      onClick={() => void selectHistory(entry.file)}
                      className={`mb-0.5 flex w-full cursor-pointer flex-col rounded px-2 py-1.5 text-left ${
                        historyFile === entry.file ? "bg-selected" : "hover:bg-hover"
                      }`}
                    >
                      <span className="truncate text-[12px] text-ink">
                        {entry.savedAt}
                      </span>
                      <span className="text-[10px] text-muted">
                        {sizeLabel(entry.size)}
                      </span>
                    </button>
                  ))
                )}
              </div>
              <div className="min-w-0 flex-1 overflow-auto p-3">
                {historyText ? (
                  <div className="selectable">
                    <Markdown text={stripFrontmatter(historyText)} />
                  </div>
                ) : (
                  <div className="text-[12px] text-muted">
                    {historyBusy ? "读取中…" : "选左边一版查看内容。"}
                  </div>
                )}
              </div>
            </div>

            {historyError && (
              <div className="selectable whitespace-pre-wrap break-words border-t border-line/60 px-4 py-2 text-[12px] text-danger">
                {historyError}
              </div>
            )}

            <div className="flex items-center gap-2 border-t border-line/60 px-4 py-3">
              {confirmRestore ? (
                <>
                  <span className="text-[11px] text-muted">
                    当前版本会先存进历史，再换成这一版。
                  </span>
                  <button
                    onClick={() => void restore()}
                    disabled={restoring}
                    className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    {restoring ? "恢复中…" : "确认恢复"}
                  </button>
                  <button
                    onClick={() => setConfirmRestore(false)}
                    disabled={restoring}
                    className="cursor-pointer rounded px-3 py-1.5 text-[12px] text-muted hover:text-ink disabled:opacity-50"
                  >
                    取消
                  </button>
                </>
              ) : (
                <button
                  onClick={() => setConfirmRestore(true)}
                  disabled={!historyFile || historyBusy}
                  className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  恢复这一版
                </button>
              )}
              <button
                onClick={() => setHistoryOpen(false)}
                className="ml-auto cursor-pointer rounded px-3 py-1.5 text-[12px] text-muted hover:text-ink"
              >
                关闭
              </button>
            </div>
          </div>
        </div>
      )}

      {confirmArchive && (
        <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
          <div className="dialog-card w-[420px] rounded-lg border border-line bg-canvas shadow-2xl">
            <div className="flex items-center justify-between border-b border-line px-4 py-3">
              <span className="min-w-0 truncate font-semibold">
                归档技能 · {title}
              </span>
              <button
                onClick={() => setConfirmArchive(false)}
                className="shrink-0 cursor-pointer text-muted hover:text-ink"
                aria-label="关闭"
              >
                <XIcon className="h-4 w-4" />
              </button>
            </div>
            <div className="space-y-3 p-4 text-[12px] leading-relaxed">
              <div>
                会把这条技能移到同目录的
                <code className="mx-0.5 rounded bg-hover px-1 py-0.5">.archive/</code>
                下，<strong className="text-ink">不删文件</strong>
                ，但模型之后看不到它了。需要回来时在左栏「归档技能」里恢复。
              </div>
              {archiveError && (
                <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-danger">
                  {archiveError}
                </div>
              )}
              {/* 底部按钮靠右，取消在左、主操作在右（用户 2026-11-18 定）。 */}
              <div className="flex items-center justify-end gap-2 border-t border-line/60 pt-3">
                <button
                  onClick={() => setConfirmArchive(false)}
                  disabled={archiveBusy}
                  className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink"
                >
                  取消
                </button>
                <button
                  onClick={() => void archive()}
                  disabled={archiveBusy}
                  className="flex cursor-pointer items-center gap-1.5 rounded bg-danger px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  {archiveBusy ? "归档中…" : "归档"}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
