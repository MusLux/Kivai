import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import { createPortal } from "react-dom";
import { open } from "@tauri-apps/plugin-dialog";
import { api, errText } from "../lib/ipc";
import {
  AiModelIcon,
  CheckIcon,
  ChevronDown,
  ChevronRight,
  DepthIcon,
  GearIcon,
  GlobeIcon,
  InfoIcon,
  KeyIcon,
  KeyOffIcon,
  MonitorIcon,
  MoonIcon,
  RefreshIcon,
  SearchIcon,
  SpeakerIcon,
  SunIcon,
  TrashIcon,
  XIcon,
} from "./icons";
import { ModelPicker } from "./ModelPicker";
import { ConfirmActionDialog } from "./ConfirmActionDialog";
import { PopMenu, PopMenuDivider, PopMenuItem, PopMenuLabel } from "./PopMenu";
import {
  FONT_SCALES,
  SHORTCUT_DEFS,
  bindingFromEvent,
  defaultShortcuts,
  formatBinding,
  shortcutConflict,
} from "../lib/preferences";
import type {
  FontScale,
  ShortcutId,
  ShortcutMap,
  ThemeMode,
} from "../lib/preferences";
import type {
  AppearanceState,
  AppInfo,
  AsrProtocol,
  CustomWebSpec,
  DeepState,
  EmbeddingEndpoint,
  Endpoint,
  MemoryStatusInfo,
  MediaRole,
  MediaRootState,
  MediaState,
  ModelInfo,
  ModelKind,
  OcrStatus,
  OcrTestResult,
  Protocol,
  ProviderCatalogEntry,
  ProviderModel,
  SpeechPreview,
  SpeechState,
  CurrentVoice,
  VoiceStatus,
  WebProviderInfo,
  WebRole,
  WebState,
} from "../types";

const LOCAL_HINT = "http://127.0.0.1:11434";

/** 服务商协议给人看的名字。 */
function protocolLabel(protocol: Protocol): string {
  switch (protocol) {
    case "ollama":
      return "Ollama 原生";
    case "anthropic":
      return "Anthropic Messages";
    case "openai-responses":
      return "OpenAI Responses";
    default:
      return "OpenAI 兼容";
  }
}

/** 列表里服务商类型的徽章。老数据里的 local/cloud 还会出现一阵子。 */
function kindLabel(kind: Endpoint["kind"]): string | null {
  switch (kind) {
    case "third_party":
      return "第三方";
    case "custom":
      return "自定义";
    case "builtin":
      return "内置";
    // 迁移前的老类型不再画徽章：它们现在按自定义服务商使用。
    case "local":
    case "cloud":
    default:
      return null;
  }
}

/** 地址是不是指向本机。没有 Key 对本地服务是正常的，不该标红。 */
function isLocalAddress(base: string): boolean {
  try {
    const host = new URL(base).hostname.toLowerCase();
    return host === "localhost" || host === "127.0.0.1" || host === "[::1]";
  } catch {
    return false;
  }
}

/** 设置左侧的四个模块。导出给 App：打开设置时要指明从哪一页进。 */
export type SectionId = "general" | "models" | "web" | "deep";

const SECTIONS = [
  { id: "general", label: "通用设置", icon: GearIcon },
  { id: "models", label: "模型", icon: AiModelIcon },
  { id: "web", label: "联网设置", icon: GlobeIcon },
  { id: "deep", label: "深度设置", icon: DepthIcon },
] as const;

export function SettingsDialog({
  endpoints,
  info,
  deep,
  themeMode,
  fontScale,
  shortcuts,
  appearance,
  webOn,
  voice,
  ocr,
  sessionId,
  onVoiceChanged,
  onOcrChanged,
  initialSection = "general",
  focusWorkspace = false,
  onClose,
  onSaved,
  onDeleted,
  onDeepChanged,
  onThemeMode,
  onFontScale,
  onShortcutsChanged,
  onToggleWeb,
  onResetAppearance,
}: {
  endpoints: Endpoint[];
  info: AppInfo | null;
  deep: DeepState | null;
  themeMode: ThemeMode;
  fontScale: FontScale;
  shortcuts: ShortcutMap;
  /** 扩展工具当前应用的外观；`null` / `active=false` 时这块不显示。 */
  appearance: AppearanceState | null;
  /**
   * 联网开关。以前在输入框底下，2026-11-05 挪进「联网设置」：现在是一个全局许可，
   * 不再和「推理等级」挤在输入框那一行。
   */
  webOn: boolean;
  onToggleWeb: (on: boolean) => void;
  /** 语音输入现状。判据在后端，这里只展示和触发授权/刷新。 */
  voice: VoiceStatus | null;
  /** 当前会话：项目里的语音插件要按它解析来源。 */
  sessionId: string | null;
  /** 授权/刷新之后让 App 重读状态。 */
  onVoiceChanged: () => void;
  /** 文字识别现状。提供方选择和云端模型都在模型页。 */
  ocr: OcrStatus | null;
  /** 开关、授权、换提供方或换云端模型之后让 App 重读状态。 */
  onOcrChanged: () => void;
  /**
   * 从哪一页打开。零消息首屏的「配置模型」、以及还没有任何接入点时执行的
   * `/model`，直接落在 AI模型页去新增接入点。对话框每次打开都是重新挂载的，
   * 读一次就够。
   */
  initialSection?: SectionId;
  /**
   * 打开后把「工作目录」那块滚到视野里。首屏的「添加工作目录」用：通用设置页
   * 上面还有外观、字号，光落到这一页用户还得自己往下找。
   */
  focusWorkspace?: boolean;
  onClose: () => void;
  onSaved: (ep: Endpoint) => void;
  onDeleted: (id: string) => void;
  onDeepChanged: (d: DeepState) => void;
  onThemeMode: (mode: ThemeMode) => void;
  onFontScale: (scale: FontScale) => void;
  onShortcutsChanged: (map: ShortcutMap) => void;
  /** 把扩展工具应用的背景图和字体恢复默认。 */
  onResetAppearance: () => Promise<void>;
}) {
  const [section, setSection] = useState<SectionId>(initialSection);
  const [editing, setEditing] = useState<Endpoint | null>(null);
  const [creating, setCreating] = useState(false);
  const [configError, setConfigError] = useState<string | null>(null);
  /** 从通用设置「配置」跳过来时要默认展开的模型卡片。 */
  const [mediaFocus, setMediaFocus] = useState<"audio" | null>(null);

  // 从首屏「添加工作目录」进来时把那一块滚到顶上；等一帧再滚，让内容先完成布局。
  useEffect(() => {
    if (!focusWorkspace) return;
    const frame = requestAnimationFrame(() => {
      document
        .getElementById("settings-workspace")
        ?.scrollIntoView({ block: "start" });
    });
    return () => cancelAnimationFrame(frame);
  }, [focusWorkspace]);

  const showForm = section === "models" && (creating || editing !== null);

  /** 切模块时收掉接入点表单，免得切去别处再切回来还停在半张表单上。 */
  function go(next: SectionId) {
    setSection(next);
    setMediaFocus(null);
    if (next !== "models") {
      setEditing(null);
      setCreating(false);
    }
  }

  /** 跳到模型页并展开指定的模型卡片（通用设置的「配置」按钮用）。 */
  function openMediaCard(role: "audio") {
    setMediaFocus(role);
    setEditing(null);
    setCreating(false);
    setSection("models");
  }

  return (
    <div className="dialog-backdrop fixed inset-0 z-40 flex items-center justify-center p-8">
      <div
        className="dialog-card flex h-[640px] max-h-full w-[900px] max-w-full flex-col overflow-hidden rounded-xl border border-line bg-canvas shadow-2xl"
        // 设置是整页表单，按「大号对话框」那一档跟主题走：能透出背后的界面，
        // 但保留模糊和 0.86 的不透明下限，见 index.css 的 `sheet`。
        data-surface="sheet"
      >
        <div className="flex shrink-0 items-center justify-between border-b border-line px-5 py-3">
          <span className="font-semibold">设置</span>
          <div className="flex items-center gap-2">
            {/* 配置文件是服务商和模型目录的唯一事实来源。入口只放在新增/编辑
                界面（用户 2026-12-01 定的），别的设置页不出现。 */}
            {showForm && (
              <button
                onClick={() => {
                  setConfigError(null);
                  void api
                    .openModelConfig()
                    .catch((e) => setConfigError(errText(e)));
                }}
                className="cursor-pointer rounded border border-line px-2 py-1 text-[11px] leading-none text-muted hover:border-accent hover:text-accent"
                data-tip="用默认程序打开数据目录下的 models.yml"
              >
                打开配置文件
              </button>
            )}
            <button
              onClick={onClose}
              className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
              data-tip="关闭（Esc）"
              aria-label="关闭"
            >
              <XIcon className="h-3.5 w-3.5" />
            </button>
          </div>
        </div>
        {configError && (
          <div className="shrink-0 selectable whitespace-pre-wrap break-words border-b border-danger/30 bg-danger/5 px-5 py-1.5 text-[11px] text-danger">
            打不开配置文件：{configError}
          </div>
        )}

        <div className="flex min-h-0 flex-1">
          {/* 左边只放模块名，不放具体设置：设置项一多，单栏滚到底的方式就找不到东西了。 */}
          <nav className="flex w-52 shrink-0 flex-col gap-2.5 overflow-y-auto border-r border-line bg-panel/60 p-2">
            {SECTIONS.map((item) => {
              const on = section === item.id;
              return (
                <button
                  key={item.id}
                  onClick={() => go(item.id)}
                  className={`flex items-center gap-2.5 rounded-md px-2.5 py-2.5 text-left text-ink ${
                    // 选中只加深底色，悬停再浅一档；字色始终不变（用户 2026-10-29）。
                    on ? "bg-selected" : "hover:bg-hover"
                  }`}
                >
                  {/* 图标和模块名共用 20px 的行高：图标放进同高的槽里垂直居中，
                      不再靠 `mt-0.5` 去猜字号行盒，四个模块的图标才会落在同一条
                      基线上（用户 2026-10-28：「图标和名称没有对齐」）。
                      2026-10-28 用户又去掉了模块名下面的介绍，改成单行；
                      间隔从 2px 放大到 10px，撑住原来两行占的高度。 */}
                  <span className="flex h-5 w-4 shrink-0 items-center justify-center">
                    <item.icon className="h-4 w-4" />
                  </span>
                  <span
                    className={`min-w-0 text-[13px] leading-5 ${on ? "font-medium" : ""}`}
                  >
                    {item.label}
                  </span>
                </button>
              );
            })}
          </nav>

          {/* 表单态自己管滚动：内容区不滚，表单内部滚，底部的取消/保存在框外，
              参照技能编辑器的结构（用户 2026-12-12 定）。列表/设置态照旧整栏滚。 */}
          <div
            className={`min-w-0 flex-1 ${
              showForm
                ? "flex min-h-0 flex-col overflow-hidden"
                : "overflow-y-auto"
            }`}
          >
            {showForm ? (
              <EndpointForm
                key={editing?.id ?? "new"}
                initial={editing}
                endpoints={endpoints}
                onCancel={() => {
                  setEditing(null);
                  setCreating(false);
                }}
                onSaved={(ep) => {
                  onSaved(ep);
                  setEditing(null);
                  setCreating(false);
                }}
              />
            ) : (
              <div className="p-5">
                {section === "general" && (
                  <GeneralSection
                    info={info}
                    themeMode={themeMode}
                    fontScale={fontScale}
                    shortcuts={shortcuts}
                    deep={deep}
                    appearance={appearance}
                    voice={voice}
                    sessionId={sessionId}
                    onVoiceChanged={onVoiceChanged}
                    onOpenVoiceModel={() => openMediaCard("audio")}
                    onThemeMode={onThemeMode}
                    onFontScale={onFontScale}
                    onShortcutsChanged={onShortcutsChanged}
                    onDeepChanged={onDeepChanged}
                    onResetAppearance={onResetAppearance}
                  />
                )}

                {section === "models" && (
                  <EndpointList
                    endpoints={endpoints}
                    voice={voice}
                    ocr={ocr}
                    sessionId={sessionId}
                    focusMedia={mediaFocus}
                    onCreate={() => setCreating(true)}
                    onEdit={(ep) => setEditing(ep)}
                    onDeleted={onDeleted}
                    onVoiceChanged={onVoiceChanged}
                    onOcrChanged={onOcrChanged}
                  />
                )}

                {section === "web" && (
                  <WebSettingsSection
                    endpoints={endpoints}
                    webOn={webOn}
                    onToggleWeb={onToggleWeb}
                  />
                )}

                {/* 深度设置的标题行里带激活状态和钥匙，所以标题由 DeepSection 自己渲染。 */}
                {section === "deep" && (
                  <DeepSection deep={deep} onChanged={onDeepChanged} />
                )}
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}

/** 右侧每个模块的标题，样式统一，省得每个分区各写一套。 */
function PaneHeading({
  title,
  desc,
  action,
}: {
  title: string;
  desc: string;
  /** 标题旁的额外内容（深度设置把激活状态和钥匙放在这里）。 */
  action?: ReactNode;
}) {
  return (
    <div className="mb-4">
      <div className="flex items-center gap-2">
        <div className="text-[15px] font-semibold">{title}</div>
        {action}
      </div>
      <div className="mt-0.5 text-[11px] leading-relaxed text-muted">{desc}</div>
    </div>
  );
}

// ─────────────────────────── 列表 ───────────────────────────

function EndpointList({
  endpoints,
  voice,
  ocr,
  sessionId,
  focusMedia,
  onCreate,
  onEdit,
  onDeleted,
  onVoiceChanged,
  onOcrChanged,
}: {
  endpoints: Endpoint[];
  /** 语音输入现状：提供方选择和开关状态都展示在「语音识别模型」卡片里。 */
  voice: VoiceStatus | null;
  /** 文字识别现状：提供方选择展示在「文字识别/视觉模型」卡片里。 */
  ocr: OcrStatus | null;
  /** 当前会话：项目里的本地语音插件要按它解析来源。 */
  sessionId: string | null;
  /** 进来时要默认展开并滚到的模型卡片。 */
  focusMedia: "audio" | null;
  onCreate: () => void;
  onEdit: (ep: Endpoint) => void;
  onDeleted: (id: string) => void;
  /** 语音模型、协议或提供方改了之后让 App 重读语音状态。 */
  onVoiceChanged: () => void;
  /** 文字识别的云端模型或提供方改了之后让 App 重读识别状态。 */
  onOcrChanged: () => void;
}) {
  /** 服务商列表默认展开（用户 2026-12-02 定）；折叠箭头仍可手动收起。 */
  const [endpointsOpen, setEndpointsOpen] = useState(true);
  /** 正在等二次确认的删除目标；null 表示没弹框。 */
  const [deleting, setDeleting] = useState<Endpoint | null>(null);

  async function remove(ep: Endpoint) {
    // 界面删除是明确的意图：列表里移除，库里连加密的 Key 一起删。
    // 失败直接抛给确认框显示，不再在列表顶部挂一条错误。
    await api.deleteProvider(ep.id);
    onDeleted(ep.id);
    setDeleting(null);
  }

  return (
    <div>
      <PaneHeading
        title="模型"
        desc="模型服务商是模型的来源。对话模型在输入框右下角按会话选；提炼、图像、视频、配音、语音识别和文字识别的模型在这一页选。"
      />

      <div className="space-y-5">
        <section className="rounded-lg border border-line/60 bg-panel/60 p-3.5">
          <div className="flex items-center gap-2">
            <button
              onClick={() => setEndpointsOpen((v) => !v)}
              className="flex min-w-0 flex-1 cursor-pointer items-center gap-1.5 text-left"
              aria-expanded={endpointsOpen}
              data-tip={endpointsOpen ? "收起" : "展开"}
            >
              <ChevronDown
                className={`h-3.5 w-3.5 shrink-0 text-muted transition-transform ${
                  endpointsOpen ? "" : "-rotate-90"
                }`}
              />
              <span className="shrink-0 text-[13px] font-medium">模型服务商</span>
              <span className="truncate text-[11px] text-muted">
                第三方服务商或自定义模型 API
                {endpoints.length > 0 && ` · 已配置 ${endpoints.length} 个`}
              </span>
            </button>
          </div>

          {endpointsOpen && (
            <div className="mt-2.5">
              {endpoints.length === 0 ? (
                <div className="px-0.5 py-2 text-[12px] leading-relaxed text-muted">
                  还没有配置模型服务商。点下面的「添加模型服务商」选一个第三方服务商
                  （比如 DeepSeek），或者接入自己的模型 API。
                </div>
              ) : (
                <div className="space-y-1.5">
                  {endpoints.map((ep) => (
                    <div
                      key={ep.id}
                      className="rounded-lg border border-line/60 bg-panel hover:border-accent"
                    >
                      <div className="flex items-center gap-3 px-3 py-2">
                        {/* 单击卡片不做任何事；双击卡片主体才进编辑页（用户 2026-12-09 定）。
                            「编辑」按钮是给不想双击的人留的入口。 */}
                        <div
                          onDoubleClick={() => onEdit(ep)}
                          className="flex min-w-0 flex-1 cursor-pointer select-none items-center gap-3 text-left"
                        >
                          <div className="min-w-0 flex-1">
                            <div className="flex items-center gap-2">
                              <span className="truncate text-[13px]">{ep.label}</span>
                              {kindLabel(ep.kind) && (
                                <span className="shrink-0 rounded bg-accent-soft px-1.5 text-[11px] text-accent">
                                  {kindLabel(ep.kind)}
                                </span>
                              )}
                              <span className="shrink-0 text-[11px] text-muted">
                                {protocolLabel(ep.protocol)}
                              </span>
                              {!isLocalAddress(ep.baseUrl) && (
                                <span
                                  className={`shrink-0 text-[11px] ${
                                    ep.hasApiKey ? "text-muted" : "text-danger"
                                  }`}
                                >
                                  {ep.hasApiKey ? "已存 Key" : "没有 Key"}
                                </span>
                              )}
                              <span className="shrink-0 text-[11px] text-muted">
                                模型 {ep.models.length}
                              </span>
                            </div>
                            <div className="truncate text-[11px] text-muted">
                              {ep.baseUrl}
                            </div>
                          </div>
                        </div>
                        <button
                          type="button"
                          onClick={() => onEdit(ep)}
                          className="shrink-0 cursor-pointer text-[12px] text-accent"
                        >
                          编辑
                        </button>
                        <button
                          type="button"
                          onClick={() => setDeleting(ep)}
                          className="shrink-0 cursor-pointer text-[12px] text-muted hover:text-danger"
                        >
                          删除
                        </button>
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}

          {/* 添加入口常驻展开：虚线外框，宽度和上面的服务商卡片一致（用户 2026-12-02 定）。 */}
          <button
            onClick={onCreate}
            className="mt-2 flex w-full cursor-pointer items-center justify-center gap-1 rounded-lg border border-dashed border-line/60 py-2.5 text-[13px] hover:border-accent hover:text-accent"
          >
            <span className="text-[14px] leading-none">+</span>
            添加模型服务商
          </button>
        </section>

        {/* 对话模型不在这里：2026-11-15 起按会话记，选择器在输入框右下角。
            这一页只管理接入点，以及提炼/图像/视频/配音/语音识别这些其他
            用途的模型。 */}

        {/* 联网的搜索/抓取来源和提炼模型在左边的「联网」模块里（它是基础功能，
            不放在 `deep.enabled` 里面）。 */}

        {/* 图像 / 视频 / 配音和联网一样是**基础功能**那层：深度AI 开关不影响它们。
            这里只选模型；真正生成由对话模型调用内置工具完成。
            顺序按用户 2026-10-30 定的：放在提炼模型下面。 */}
        <MediaSection
          endpoints={endpoints}
          voice={voice}
          ocr={ocr}
          sessionId={sessionId}
          focusMedia={focusMedia}
          onVoiceChanged={onVoiceChanged}
          onOcrChanged={onOcrChanged}
        />
      </div>

      {deleting && (
        <ConfirmActionDialog
          title={`删除服务商「${deleting.label}」？`}
          actionLabel="删除"
          busyLabel="删除中…"
          tone="danger"
          icon={<TrashIcon className="h-3.5 w-3.5" />}
          onCancel={() => setDeleting(null)}
          onConfirm={() => remove(deleting)}
        >
          <p>
            从模型服务商列表里移除这个服务商，并删除已保存的 Key。用到它的模型会从选择项里消失，需要重新配置；已有聊天记录不受影响。
          </p>
        </ConfirmActionDialog>
      )}
    </div>
  );
}

// ─────────────────────────── 通用设置 ───────────────────────────

const THEME_OPTIONS = [
  { id: "dark", label: "深色", icon: MoonIcon },
  { id: "light", label: "浅色", icon: SunIcon },
  { id: "system", label: "跟随系统", icon: MonitorIcon },
] as const;

function GeneralSection({
  info,
  themeMode,
  fontScale,
  shortcuts,
  deep,
  appearance,
  voice,
  sessionId,
  onVoiceChanged,
  onOpenVoiceModel,
  onThemeMode,
  onFontScale,
  onShortcutsChanged,
  onDeepChanged,
  onResetAppearance,
}: {
  info: AppInfo | null;
  themeMode: ThemeMode;
  fontScale: FontScale;
  shortcuts: ShortcutMap;
  deep: DeepState | null;
  appearance: AppearanceState | null;
  voice: VoiceStatus | null;
  sessionId: string | null;
  onVoiceChanged: () => void;
  /** 跳到「模型」页并展开「语音识别模型」卡片。 */
  onOpenVoiceModel: () => void;
  onThemeMode: (mode: ThemeMode) => void;
  onFontScale: (scale: FontScale) => void;
  onShortcutsChanged: (map: ShortcutMap) => void;
  onDeepChanged: (d: DeepState) => void;
  onResetAppearance: () => Promise<void>;
}) {
  const zoom = FONT_SCALES.find((s) => s.id === fontScale)?.zoom ?? 1;
  const [resetting, setResetting] = useState(false);
  const [resetError, setResetError] = useState<string | null>(null);

  return (
    <div>
      <PaneHeading
        title="通用设置"
        desc="外观、字号、快捷键，以及这台机器上的数据放在哪。"
      />

      {/* 2026-12-12 用户要求：每块之间用一条细线隔开，整页更像一张连续的
          设置列表，而不是各自漂着的卡片。细线只画在块与块之间，首尾不留。 */}
      <div className="divide-y divide-line/60 [&>*]:py-5 [&>*:first-child]:pt-0 [&>*:last-child]:pb-0">
        <section>
          <SectionLabel title="外观" />
          <div className="grid grid-cols-3 gap-2">
            {THEME_OPTIONS.map((option) => {
              const on = themeMode === option.id;
              return (
                <button
                  key={option.id}
                  onClick={() => onThemeMode(option.id)}
                  className={`flex flex-col items-center gap-1.5 rounded-lg border px-3 py-3 text-ink ${
                    on
                      ? "border-accent bg-selected"
                      : "border-line hover:border-accent/50 hover:bg-hover"
                  }`}
                >
                  <option.icon className="h-4 w-4" />
                  <span className={`text-[12px] ${on ? "font-medium" : ""}`}>
                    {option.label}
                  </span>
                </button>
              );
            })}
          </div>
          {themeMode === "system" && (
            <div className="mt-1.5 text-[11px] leading-relaxed text-muted">
              跟着 Windows 的深浅色走；系统切换时界面会立即跟着换。
            </div>
          )}
          {/* 只有扩展工具真的应用了外观才出现；没装/没应用时这一块不存在。 */}
          {appearance?.active && (
            <div className="mt-2 flex items-start justify-between gap-3 rounded-lg border border-line bg-panel/60 px-3 py-2">
              <div className="min-w-0">
                <div className="truncate text-[12px] text-ink">
                  扩展外观 · {appearance.sourceName ?? appearance.sourceId}
                </div>
                <div className="text-[11px] leading-relaxed text-muted">
                  背景图和字体来自这个工具；恢复默认不会关掉工具。
                </div>
                {resetError && (
                  <div className="mt-1 text-[11px] leading-relaxed text-danger">
                    {resetError}
                  </div>
                )}
              </div>
              <button
                disabled={resetting}
                onClick={() => {
                  setResetting(true);
                  setResetError(null);
                  void onResetAppearance()
                    .catch((e) => setResetError(errText(e)))
                    .finally(() => setResetting(false));
                }}
                className="shrink-0 cursor-pointer rounded-md border border-line px-2.5 py-1 text-[12px] text-ink hover:border-accent/50 hover:bg-hover disabled:cursor-default disabled:opacity-60"
              >
                {resetting ? "恢复中…" : "恢复默认"}
              </button>
            </div>
          )}
        </section>

        <section>
          <SectionLabel title="字号大小" hint={`当前 ${Math.round(zoom * 100)}%`} />
          <div className="inline-flex rounded-lg border border-line bg-panel/60 p-1">
            {FONT_SCALES.map((option) => {
              const on = fontScale === option.id;
              return (
                <button
                  key={option.id}
                  onClick={() => onFontScale(option.id)}
                  className={`min-w-14 cursor-pointer rounded-md px-3 py-1.5 text-[12px] text-ink ${
                    on ? "bg-selected" : "hover:bg-hover"
                  }`}
                >
                  {option.label}
                </button>
              );
            })}
          </div>
          <div className="mt-1.5 text-[11px] leading-relaxed text-muted">
            整个界面一起缩放，标题栏和侧栏也会跟着变；立即生效。
          </div>
        </section>

        <WorkspaceSection deep={deep} onChanged={onDeepChanged} />

        {/* 2026-11-08 用户要求：语音输入挪到工作目录下面。
            2026-12-15 起这里只管话筒按钮的显示开关；模型选择挪到「模型 → 语音识别模型」，
            文字识别整块也挪到「模型 → 文字识别/视觉模型」，不再留开关。 */}
        <VoiceSection
          voice={voice}
          sessionId={sessionId}
          onChanged={onVoiceChanged}
          onOpenVoiceModel={onOpenVoiceModel}
        />

        <ShortcutSection
          shortcuts={shortcuts}
          onChanged={onShortcutsChanged}
        />

        <MediaStorageSection />

        <section>
          <SectionLabel title="数据目录与版本" />
          <div className="divide-y divide-line/50 rounded-lg border border-line/60 bg-panel/60">
            <div className="flex items-start gap-4 px-3 py-2.5">
              <span className="w-24 shrink-0 text-[12px] text-muted">Kivai 版本</span>
              <span className="min-w-0 flex-1 selectable font-mono text-[12px]">
                {info ? info.version : "读不到"}
              </span>
            </div>
            <div className="flex items-start gap-4 px-3 py-2.5">
              <span className="w-24 shrink-0 text-[12px] text-muted">数据目录</span>
              <span className="min-w-0 flex-1 selectable break-all font-mono text-[12px]">
                {info ? info.dbPath : "读不到"}
              </span>
            </div>
          </div>
        </section>
      </div>
    </div>
  );
}

/**
 * 媒体保存位置：图片、视频、音频统一放在这里，按会话自动建子文件夹。
 *
 * 换位置只影响以后生成的文件，**不搬旧文件**：库里的绝对路径还指着老位置，
 * 老文件继续能看、能听、能删。
 */
function MediaStorageSection() {
  const [state, setState] = useState<MediaRootState | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    api
      .getMediaRoot()
      .then((s) => {
        if (alive) setState(s);
      })
      .catch((e) => {
        if (alive) setError(errText(e));
      });
    return () => {
      alive = false;
    };
  }, []);

  async function save(path: string | null) {
    setBusy(true);
    setError(null);
    try {
      setState(await api.setMediaRoot(path));
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function chooseDir() {
    setError(null);
    try {
      const picked = await open({
        directory: true,
        multiple: false,
        title: "选一个文件夹，存放生成的图片、视频和音频",
        defaultPath: state?.path ?? undefined,
      });
      if (typeof picked !== "string") return;
      await save(picked);
    } catch (e) {
      setError(errText(e));
    }
  }

  const custom = state != null && state.path !== state.defaultPath;

  return (
    <section id="settings-media-root">
      <SectionLabel title="媒体保存位置" hint="图片、视频、音频" />
      <div className="flex items-center gap-2">
        <div className="min-w-0 flex-1 selectable truncate rounded border border-line bg-panel px-2.5 py-1.5 font-mono text-[12px]">
          {state ? state.path : <span className="text-muted">读不到</span>}
        </div>
        <button
          onClick={() => void chooseDir()}
          disabled={busy || !state}
          className="shrink-0 cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
        >
          更改…
        </button>
        {custom && (
          <button
            onClick={() => void save(null)}
            disabled={busy}
            className="shrink-0 cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-danger hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
          >
            恢复默认
          </button>
        )}
      </div>
      <div className="mt-1.5 text-[11px] leading-relaxed text-muted">
        图片、视频、音频都放在这里，按会话自动分文件夹。换位置只影响以后生成的文件，旧文件不搬、照常能看。
      </div>
      {state?.note && (
        <div className="mt-1.5 text-[11px] leading-relaxed text-danger">{state.note}</div>
      )}
      {error && <div className="mt-1.5 text-[11px] text-danger">{error}</div>}
    </section>
  );
}

function SectionLabel({ title, hint }: { title: string; hint?: string }) {
  return (
    <div className="mb-2 flex items-baseline gap-2">
      <span className="text-[13px] font-medium">{title}</span>
      {hint && <span className="text-[11px] text-muted">{hint}</span>}
    </div>
  );
}

/**
 * 「详情」小图标：点开/收起一项的说明文字。默认收起，展开后图标变强调色。
 *
 * 2026-11-15 用户要求把几段说明都从界面上收起来，只留一个图标入口，
 * 免得设置页被说明文字撑长。提示走全局 `data-tip`。
 */
function DetailsButton({
  open,
  onToggle,
}: {
  open: boolean;
  onToggle: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onToggle}
      aria-label={open ? "收起详情" : "详情"}
      aria-expanded={open}
      data-tip={open ? "收起" : "详情"}
      className={`shrink-0 cursor-pointer rounded p-1 leading-none transition-colors hover:bg-hover ${
        open ? "text-accent" : "text-muted hover:text-ink"
      }`}
    >
      <InfoIcon className="h-3.5 w-3.5" />
    </button>
  );
}

/**
 * 语音输入：这里只管输入框里话筒按钮的显示开关。
 *
 * 2026-12-15 用户要求：本地插件还是云端模型不在这里选，挪到「模型 → 语音识别模型」
 * 卡片里（和云端语音配置放在一起）。这里标题旁只显示模型选择的状态（可用 / 不可用，
 * 本地插件还是云端模型），详情里是说明文字和「配置」入口——点它跳到模型页并展开
 * 「语音识别模型」卡片。
 */
function VoiceSection({
  voice,
  sessionId,
  onChanged,
  onOpenVoiceModel,
}: {
  voice: VoiceStatus | null;
  sessionId: string | null;
  onChanged: () => void;
  /** 跳到「模型」页并展开「语音识别模型」卡片。 */
  onOpenVoiceModel: () => void;
}) {
  const [toggling, setToggling] = useState(false);
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function toggle(enabled: boolean) {
    setToggling(true);
    setError(null);
    try {
      await api.voiceSetEnabled(sessionId, enabled);
      onChanged();
    } catch (e) {
      setError(errText(e));
    } finally {
      setToggling(false);
    }
  }

  const providers = voice?.providers ?? [];
  const active = providers.find((p) => p.active) ?? null;
  const enabled = voice?.enabled ?? false;

  // 标题旁的状态只说模型：可不可用、用的是本地插件还是云端模型。
  // 开关本身看右边的 Switch，不再重复写「已开启 / 已关闭」。
  const hint = !voice
    ? "读取中…"
    : active
      ? `可用 · ${active.kind === "cloud" ? "云端模型" : "本地插件"}`
      : "不可用";

  const activeLabel = active
    ? active.kind === "cloud"
      ? (active.detail ?? active.name)
      : active.name
    : null;

  // 只有真正在用的那一方决定隐私文案；没在用就不提具体服务。
  const privacy = !active
    ? "录音只在内存里，不落盘；配置可用的提供方后才能识别。"
    : active.kind === "cloud"
      ? active.endpointKind === "local"
        ? "录音只在内存里；停止后发往本机服务识别，不落盘、不出这台机器。"
        : active.streaming
          ? "录音只在内存里；实时模型边说边上传用于识别，不保存音频文件。"
          : "录音只在内存里；停止后上传一次用于识别，不保存音频文件。"
      : "录音只在内存里，识别在本机完成，不落盘、不出网。";

  return (
    <section>
      <div className="mb-2 flex items-center justify-between gap-3">
        <SectionLabel title="语音输入" hint={hint} />
        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={() => setDetailsOpen((v) => !v)}
            disabled={!voice}
            aria-expanded={detailsOpen}
            data-tip={detailsOpen ? "收起详情" : "语音输入详情"}
            className={`cursor-pointer rounded p-1 hover:bg-hover ${
              detailsOpen ? "text-accent" : "text-muted hover:text-ink"
            } disabled:cursor-default disabled:opacity-50`}
          >
            <InfoIcon className="h-3.5 w-3.5" />
          </button>
          <Switch
            on={enabled}
            disabled={!voice || toggling}
            onChange={(on) => void toggle(on)}
          />
        </div>
      </div>

      {!voice && (
        <div className="mt-2 rounded-lg border border-line/60 bg-panel/60 px-3 py-2 text-[12px] text-muted">
          正在读取语音状态…
        </div>
      )}

      {voice && detailsOpen && (
        <div className="mt-2 space-y-2 rounded-lg border border-line/60 bg-panel/60 px-3 py-2.5">
          <div className="text-[11px] leading-relaxed text-muted">
            打开后对话框里才会出现话筒。识别结果只写进输入框，发不发由你自己点。
          </div>
          <div className="flex items-start justify-between gap-3">
            <div className="min-w-0 text-[11px] leading-relaxed text-muted">
              当前模型：
              <span className="break-all text-ink">
                {activeLabel ?? "无（没有可用的提供方）"}
              </span>
              {!active && voice.reason && voice.enabled && (
                <span> · {voice.reason}</span>
              )}
            </div>
            <button
              type="button"
              onClick={onOpenVoiceModel}
              className="shrink-0 cursor-pointer rounded-md border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent"
            >
              配置
            </button>
          </div>
          <div className="text-[11px] leading-relaxed text-muted">
            用本地语音插件还是云端语音模型，在「模型 → 语音识别模型」里选择和授权：
            本地插件由本机识别，云端模型按接入点上传音频。
          </div>
          <div className="text-[11px] leading-relaxed text-muted">{privacy}</div>
        </div>
      )}

      {(error || voice?.lastError) && (
        <div className="mt-1.5 text-[11px] leading-relaxed text-danger">
          {error ? error : `上次识别失败：${voice?.lastError}`}
        </div>
      )}
    </section>
  );
}

/**
 * 工作目录：本机文件工具的范围。
 *
 * 2026-10-28 用户把它从深度设置挪进通用设置，同时**脱离深度AI**：这里配好，
 * 不需要打开深度AI 就能读写。项目会话仍然只认项目目录（项目仍归深度AI）。
 *
 * 几条说明文字都是界面的一部分：
 * - 不设目录就看不到任何文件，是刻意的（不默认给主目录）；
 * - 项目会话不看这里，免得用户以为坏了；
 * - 「模型需支持工具调用」必须提前说，不然本地小模型开了也没反应。
 */
function WorkspaceSection({
  deep,
  onChanged,
}: {
  deep: DeepState | null;
  onChanged: (d: DeepState) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 说明文字默认收起，只留那一行和详情图标。 */
  const [detailsOpen, setDetailsOpen] = useState(false);

  async function run(fn: () => Promise<DeepState>) {
    setBusy(true);
    setError(null);
    try {
      onChanged(await fn());
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function chooseDir() {
    setError(null);
    try {
      const picked = await open({
        directory: true,
        multiple: false,
        title: "选一个目录，让 AI 只能在这个范围里读写",
        defaultPath: deep?.workspace ?? undefined,
      });
      if (typeof picked !== "string") return;
      await run(() => api.setWorkspace(picked));
    } catch (e) {
      setError(errText(e));
    }
  }

  if (!deep) {
    return (
      <section id="settings-workspace">
        <SectionLabel title="工作目录" />
        <div className="rounded-lg border border-line/60 bg-panel/50 px-3 py-2.5 text-[11px] text-muted">
          没读到状态。重开一下应用试试。
        </div>
      </section>
    );
  }

  return (
    <section id="settings-workspace">
      <SectionLabel title="工作目录" hint="本机文件与命令的范围" />

      {/* 2026-11-15 用户要求整块说明收起来：这里只剩一行——路径、操作和详情图标
          （图标在最右侧）。外面那层卡片也去掉了，不再套一个框。 */}
      <div className="flex items-center gap-2">
          <div className="min-w-0 flex-1 selectable truncate rounded border border-line bg-panel px-2.5 py-1.5 font-mono text-[12px]">
            {deep.workspace ?? <span className="text-muted">还没有设置</span>}
          </div>
          <button
            onClick={() => void chooseDir()}
            disabled={busy}
            className="shrink-0 cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
          >
            选择…
          </button>
          {deep.workspace && (
            <button
              onClick={() => void run(() => api.setWorkspace(null))}
              disabled={busy}
              className="shrink-0 cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-danger hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
            >
              清除
            </button>
          )}
          <DetailsButton
            open={detailsOpen}
            onToggle={() => setDetailsOpen((v) => !v)}
          />
        </div>

        {detailsOpen && (
          <div className="mt-2 space-y-1 rounded border border-line/60 bg-line/10 px-2.5 py-2 text-[11px] leading-relaxed text-muted">
            <div>
              AI 只能在这个目录里读写文件、跑命令。它属于
              <strong className="text-ink">基础功能</strong>，不用打开深度AI。
            </div>
            {!deep.workspace && (
              <div>没设目录时就看不到任何文件——不替你默认，这是刻意的。</div>
            )}
            <div>
              挂在项目下的会话不看这里：它们的工作目录就是项目目录（项目行的
              <span className="text-ink"> ··· →「修改目录」</span>）。项目仍属于深度AI，
              深度设置未激活时那些会话不带本机工具。
            </div>
            <div>
              前提：模型需支持<strong className="text-ink">工具调用</strong>；
              本地小模型选了也不会生效。
            </div>
            {deep.unsupportedModels.length > 0 && (
              <div>
                试过、用不上工具调用的模型：
                <span className="selectable text-ink">
                  {deep.unsupportedModels.join("、")}
                </span>
                <div className="mt-0.5">
                  本次运行内记录，重启清空；服务商升级后可能就能用。
                </div>
              </div>
            )}
          </div>
        )}

        {/* 目录打不开是错误，不藏进详情里。 */}
        {deep.workspace && !deep.workspaceOk && (
          <div className="mt-1 text-[11px] leading-relaxed text-danger">
            目录打不开（被删、改名或盘拔了），重新选一个。
          </div>
        )}

        {error && (
          <div className="mt-2 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
            {error}
          </div>
        )}
    </section>
  );
}

/**
 * 快捷键：常规设置里只留标题、说明和「编辑快捷键」按钮，清单在弹窗里。
 *
 * 2026-12-12 用户要求照参考图改成按钮 + 弹窗，不再把一长串键位嵌在页面上。
 */
function ShortcutSection({
  shortcuts,
  onChanged,
}: {
  shortcuts: ShortcutMap;
  onChanged: (map: ShortcutMap) => void;
}) {
  const [open, setOpen] = useState(false);

  return (
    <section>
      <div className="flex items-center justify-between gap-3">
        <div className="min-w-0">
          <div className="text-[13px] font-medium">快捷键</div>
          <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
            查看和编辑当前可用的快捷键和输入操作
          </div>
        </div>
        <button
          type="button"
          onClick={() => setOpen(true)}
          className="shrink-0 cursor-pointer rounded-md border border-line bg-panel/60 px-3 py-1.5 text-[12px] text-ink hover:border-accent/60 hover:bg-hover"
        >
          编辑快捷键
        </button>
      </div>

      {open && (
        <ShortcutEditor
          shortcuts={shortcuts}
          onChanged={onChanged}
          onClose={() => setOpen(false)}
        />
      )}
    </section>
  );
}

/**
 * 快捷键编辑弹窗：搜索、逐条录制、单条/全部恢复默认。
 *
 * 录制时在 window 的 **capture** 阶段拦：App 的全局监听挂在冒泡阶段，而设置页
 * 本身就是一层对话框。不拦住的话，按 Ctrl+N 会顺手新建会话，按 Esc 会把整个
 * 设置关掉——用户还没录完，界面先没了。弹窗自己的 Esc 也走捕获阶段，
 * 先于设置页的关闭逻辑：录制中按 Esc 只取消录制，不关弹窗。
 */
function ShortcutEditor({
  shortcuts,
  onChanged,
  onClose,
}: {
  shortcuts: ShortcutMap;
  onChanged: (map: ShortcutMap) => void;
  onClose: () => void;
}) {
  const [recording, setRecording] = useState<ShortcutId | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState("");

  /** Esc：录制中取消录制，否则关弹窗；两种情况都不再传给设置页。 */
  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopImmediatePropagation();
      if (recording) {
        setRecording(null);
        setError(null);
      } else {
        onClose();
      }
    }
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [recording, onClose]);

  useEffect(() => {
    if (!recording) return;
    function onKey(e: KeyboardEvent) {
      e.preventDefault();
      e.stopPropagation();
      // Esc 由上面那个监听处理。
      if (e.key === "Escape") return;
      // 组合键是按顺序按下去的：先按 Ctrl 再按 E，中间那次 Ctrl 的 keydown
      // 不该当场报「要带 Ctrl」。
      if (
        e.key === "Control" ||
        e.key === "Alt" ||
        e.key === "Shift" ||
        e.key === "Meta" ||
        e.key === "OS" ||
        e.key === "AltGraph"
      ) {
        return;
      }
      if (e.key === "Backspace" || e.key === "Delete") {
        onChanged({ ...shortcuts, [recording!]: "" });
        setRecording(null);
        setError(null);
        return;
      }
      const binding = bindingFromEvent(e);
      if (!binding) {
        setError("要带 Ctrl 或 Alt；功能键（F1…F24）可以单独用。");
        return;
      }
      const used = shortcutConflict(shortcuts, binding, recording!);
      if (used) {
        setError(`这个组合已经被「${used.label}」用了。`);
        return;
      }
      onChanged({ ...shortcuts, [recording!]: binding });
      setRecording(null);
      setError(null);
    }
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [recording, shortcuts, onChanged]);

  function resetAll() {
    setRecording(null);
    setError(null);
    onChanged(defaultShortcuts());
  }

  const keyword = query.trim().toLowerCase();
  const defs = SHORTCUT_DEFS.filter((def) => {
    if (!keyword) return true;
    const binding = shortcuts[def.id];
    return (
      def.label.toLowerCase().includes(keyword) ||
      def.hint.toLowerCase().includes(keyword) ||
      binding.toLowerCase().includes(keyword) ||
      formatBinding(binding).toLowerCase().includes(keyword)
    );
  });

  return createPortal(
    <div
      className="dialog-backdrop fixed inset-0 z-50 flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label="快捷键"
        className="dialog-card flex max-h-[min(640px,100%)] w-[520px] max-w-full flex-col rounded-xl border border-line bg-canvas shadow-2xl"
      >
        <div className="flex shrink-0 items-center justify-between gap-3 px-5 pt-5">
          <div className="text-[15px] font-semibold">快捷键</div>
          <button
            onClick={onClose}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        <div className="shrink-0 px-5 pt-3">
          <div className="relative">
            <SearchIcon className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted" />
            <input
              autoFocus
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="搜索快捷键"
              aria-label="搜索快捷键"
              className="w-full rounded-lg border border-line bg-panel/60 py-2 pl-9 pr-3 text-[12px] outline-none focus:border-accent"
            />
          </div>
        </div>

        <div className="mt-2 min-h-0 flex-1 overflow-y-auto px-2 py-1">
          {defs.length === 0 ? (
            <div className="px-3 py-8 text-center text-[12px] text-muted">
              没有匹配的快捷键
            </div>
          ) : (
            defs.map((def) => {
              const binding = shortcuts[def.id];
              const custom = binding !== def.defaultBinding;
              const on = recording === def.id;
              return (
                <div
                  key={def.id}
                  className="flex items-center gap-2 rounded-md px-3 py-2 hover:bg-hover"
                >
                  <div className="min-w-0 flex-1">
                    <div className="truncate text-[12px]">{def.label}</div>
                    <div className="truncate text-[11px] leading-snug text-muted">
                      {def.hint}
                    </div>
                  </div>
                  {custom && !on && (
                    <button
                      onClick={() => {
                        setRecording(null);
                        setError(null);
                        onChanged({
                          ...shortcuts,
                          [def.id]: def.defaultBinding,
                        });
                      }}
                      className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
                      data-tip="这一条恢复默认"
                      aria-label={`恢复「${def.label}」的默认快捷键`}
                    >
                      <RefreshIcon className="h-3.5 w-3.5" />
                    </button>
                  )}
                  <button
                    onClick={() => {
                      setRecording(def.id);
                      setError(null);
                    }}
                    className={`min-w-[132px] shrink-0 cursor-pointer rounded-md border px-2 py-1 font-mono text-[11px] ${
                      on
                        ? "border-accent bg-accent-soft text-accent"
                        : "border-line bg-panel/60 text-ink hover:border-accent/60"
                    }`}
                  >
                    {on ? "按下新的组合键…" : formatBinding(binding)}
                  </button>
                </div>
              );
            })
          )}
        </div>

        {error && (
          <div className="mx-5 mb-2 shrink-0 selectable rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
            {error}
          </div>
        )}

        <div className="flex shrink-0 items-center justify-between gap-3 border-t border-line/60 px-5 py-3">
          <button
            onClick={resetAll}
            className="flex cursor-pointer items-center gap-1.5 text-[12px] text-muted hover:text-accent"
          >
            <RefreshIcon className="h-3.5 w-3.5" />
            恢复全部默认
          </button>
          <div className="text-right text-[11px] leading-relaxed text-muted">
            点键位开始录制；Esc 取消，Backspace 清空
          </div>
        </div>
      </div>
    </div>,
    document.body,
  );
}

// ─────────────────────────── Embedding ───────────────────────────

/**
 * Embedding 接入点：默认模型，或用户自己的 Ollama / OpenAI 兼容服务。
 *
 * 和聊天接入点分两套配置：向量维度和模型绑定，保存时会**真的算一条向量**
 * （探协议、探维度、验证这个模型确实能做 embedding），失败不写入。
 *
 * 界面上不再分「本地 / 云端」——两边的输入项完全一样，协议由后端探测。
 * 「内置」也不再作为可选项目露出来：没配置就用默认模型，需要时点「恢复默认」。
 *
 * 换向量模型会删掉已有向量（派生数据，正文不删），所以保存前先让用户确认。
 *
 * 深度记忆的**内容**仍然不显示（2026-10-16 定的），这里只有计数、时间和错误。
 */
function EmbeddingSection() {
  const [ep, setEp] = useState<EmbeddingEndpoint | null>(null);
  const [status, setStatus] = useState<MemoryStatusInfo | null>(null);
  /**
   * 已配置的服务商目录。向量模型不走服务商目录，列表只有 ID；地址和某个
   * 服务商相同时，按 ID 借那个目录里的显示名（2026-12-17）。
   */
  const [endpoints, setEndpoints] = useState<Endpoint[]>([]);
  const [formOpen, setFormOpen] = useState(false);
  const [baseUrl, setBaseUrl] = useState(LOCAL_HINT);
  const [model, setModel] = useState("");
  const [apiKey, setApiKey] = useState("");
  const [models, setModels] = useState<ModelInfo[] | null>(null);
  const [listing, setListing] = useState(false);
  /** 模型列表读成功 = 连接通过。改地址/Key 后立刻失效，得重新读。 */
  const [connected, setConnected] = useState(false);
  const [listError, setListError] = useState<string | null>(null);
  const [menuOpen, setMenuOpen] = useState(false);
  const [confirmingSave, setConfirmingSave] = useState(false);
  const [confirmingRestore, setConfirmingRestore] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const [e, s, eps] = await Promise.all([
        api.getEmbeddingEndpoint(),
        api.getMemoryStatus(),
        // 读不到目录只影响显示名，不让整段报错。
        api.listEndpoints().catch(() => [] as Endpoint[]),
      ]);
      setEp(e);
      setStatus(s);
      setEndpoints(eps);
      const custom = e !== null && e.kind !== "builtin";
      // 保存按钮只在用户点开「其他」之后才出现；已配置的接入点也先收起。
      setFormOpen(false);
      if (custom) {
        setBaseUrl(e.baseUrl);
        setModel(e.model);
        // 保存前必须重新读一次模型列表：连接通过才允许保存。
        setConnected(false);
      } else {
        setBaseUrl(LOCAL_HINT);
        setModel("");
        setConnected(false);
      }
    } catch (e) {
      setError(errText(e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  /** 地址一变，上一次「连接成功」就不代表现在的地址了。 */
  function changeBaseUrl(v: string) {
    setBaseUrl(v);
    setConnected(false);
    setModels(null);
    setListError(null);
    setMenuOpen(false);
  }

  function changeApiKey(v: string) {
    setApiKey(v);
    setConnected(false);
    setModels(null);
    setListError(null);
    setMenuOpen(false);
  }

  /** 读模型列表就是连接测试：读不出来，保存按钮保持不可用。 */
  async function loadModels() {
    if (!baseUrl.trim()) {
      setListError("请先填地址。");
      setConnected(false);
      return;
    }
    setListing(true);
    setListError(null);
    setConnected(false);
    setMenuOpen(false);
    setError(null);
    try {
      const [list, eps] = await Promise.all([
        api.listEmbeddingModels({
          baseUrl,
          apiKey: apiKey.trim() ? apiKey : null,
        }),
        // 读列表时顺手刷新一次服务商目录，刚改过的显示名能马上用上。
        api.listEndpoints().catch(() => [] as Endpoint[]),
      ]);
      setModels(list);
      setEndpoints(eps);
      setConnected(true);
    } catch (e) {
      setModels(null);
      setListError(errText(e));
    } finally {
      setListing(false);
    }
  }

  async function save() {
    setBusy(true);
    setError(null);
    setNotice(null);
    setConfirmingSave(false);
    try {
      const saved = await api.saveEmbeddingEndpoint({
        // 界面只剩「其他」一个选项，不再让用户先选本地/云端。地址是回环地址
        // 就记 local，其余记 cloud；后端只区分「默认」和「其他」，这个值不影响
        // 协议探测（`probe_embedding` 会真的试两种接口）。
        kind:
          ep && ep.kind !== "builtin"
            ? ep.kind
            : /^(https?:\/\/)?(localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0)([:/]|$)/i.test(
                baseUrl.trim(),
              )
              ? "local"
              : "cloud",
        label: ep?.label ?? "",
        baseUrl,
        model,
        // 留空 = 不改已经存过的 Key。要换就直接填新的。
        apiKey: apiKey.trim() ? apiKey : null,
      });
      setEp(saved);
      setApiKey("");
      setStatus(await api.getMemoryStatus());
      setConnected(true);
      setNotice(
        `已保存：${saved.model} · ${saved.dim} 维。已有向量会在后台按新模型分批重算。`,
      );
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function restoreDefault() {
    setBusy(true);
    setError(null);
    setNotice(null);
    setConfirmingRestore(false);
    try {
      await api.deleteEmbeddingEndpoint();
      setEp(null);
      setApiKey("");
      setBaseUrl(LOCAL_HINT);
      setModel("");
      setModels(null);
      setConnected(false);
      setListError(null);
      setFormOpen(false);
      const s = await api.getMemoryStatus();
      setStatus(s);
      setNotice(
        s.embeddingBuiltin
          ? "已恢复默认向量模型。已有向量会在后台按默认模型分批重算。"
          : "已恢复默认设置，但默认向量模型不可用：梦境暂停，深度召回按关键词匹配。",
      );
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function backfill() {
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      setStatus(await api.startMemoryBackfill());
      setNotice("已开始回填：每次梦境最多处理 50 条，消化完自动结束。");
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  const fmt = (ms: number | null) =>
    ms ? new Date(ms).toLocaleString("zh-CN", { hour12: false }) : "还没成功过";

  const custom = ep !== null && ep.kind !== "builtin";
  const defaultOk = status?.embeddingBuiltinAvailable ?? true;
  /** 连接通过 + 选了模型，才允许点保存。 */
  const canSave = connected && !!baseUrl.trim() && !!model.trim() && !busy;

  /**
   * 向量模型的显示名：同地址的服务商目录里配过这个 ID 就用目录里的名字，
   * 否则退回 ID。只影响显示，存下来的、发给服务商的仍是模型 ID。
   */
  function embeddingLabel(id: string): string {
    if (!id) return "";
    for (const e of endpoints) {
      if (e.models.length === 0) continue;
      if (!sameServiceAddress(e.baseUrl, baseUrl)) continue;
      const name = e.models.find((m) => m.id === id)?.name.trim();
      if (name) return name;
    }
    return id;
  }
  const modelLabel = embeddingLabel(model);

  return (
    <div className="mt-2.5 border-t border-line/60 pt-2">
      <div className="flex items-center gap-2">
        <span className="text-[12px] font-medium">Embedding（记忆向量）</span>
        <span
          className={`rounded px-1.5 text-[11px] ${
            custom || defaultOk
              ? "bg-accent-soft text-accent"
              : "bg-line/60 text-muted"
          }`}
        >
          {custom ? `已配置 · ${ep.dim} 维` : defaultOk ? "默认" : "默认不可用"}
        </span>
      </div>

      <div className="mt-1 text-[11px] leading-relaxed text-muted">
        梦境和深度召回要用它。没配置时用默认向量模型；也可以连接 Ollama 或
        OpenAI 兼容服务。默认模型不可用时，梦境暂停，深度召回降级成关键词。
      </div>

      <div className="mt-2 flex items-center gap-1.5">
        <button
          type="button"
          onClick={() => {
            setFormOpen((v) => !v);
            setError(null);
            setConfirmingSave(false);
          }}
          className={`cursor-pointer rounded border px-2.5 py-1 text-[12px] ${
            formOpen
              ? "border-accent text-accent"
              : "border-line text-muted hover:text-ink"
          }`}
        >
          其他
        </button>
        <span className="flex-1" />
        <button
          type="button"
          onClick={() => {
            setConfirmingRestore(true);
            setConfirmingSave(false);
          }}
          disabled={!custom || busy}
          className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-danger hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
        >
          恢复默认
        </button>
      </div>

      {confirmingRestore && (
        <div className="mt-2 rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] leading-relaxed text-danger">
          <div>
            恢复默认会删除当前向量模型算出的向量数据（日常和深度记忆的索引都会删），
            <strong>记忆正文不会删除</strong>。之后会按默认模型在后台分批重算。
          </div>
          <div className="mt-1.5 flex items-center gap-2">
            <button
              type="button"
              onClick={() => void restoreDefault()}
              disabled={busy}
              className="cursor-pointer rounded bg-danger px-2.5 py-1 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
            >
              确认恢复默认
            </button>
            <button
              type="button"
              onClick={() => setConfirmingRestore(false)}
              disabled={busy}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-ink hover:border-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              取消
            </button>
          </div>
        </div>
      )}

      {formOpen && (
        <>
          <div className="mt-2 grid grid-cols-2 gap-2">
            <Field label="地址">
              <input
                value={baseUrl}
                onChange={(e) => changeBaseUrl(e.target.value)}
                placeholder={LOCAL_HINT}
                className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
              />
            </Field>
            <Field label="API Key（云端需要，本地通常不用填）">
              <input
                type="password"
                value={apiKey}
                onChange={(e) => changeApiKey(e.target.value)}
                placeholder={ep?.hasApiKey ? "已存 Key，留空不改" : "sk-..."}
                className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
              />
            </Field>
          </div>

          <div className="mt-2 flex items-center gap-2">
            <button
              type="button"
              onClick={() => void loadModels()}
              disabled={busy || listing}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-ink hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              {listing ? "读取中…" : "读取模型"}
            </button>
            <span className="text-[11px] text-muted">
              {connected
                ? `连接成功 · ${models?.length ?? 0} 个模型`
                : listError
                  ? ""
                  : "先填地址；云端还需要 Key。"}
            </span>
          </div>

          {listError && (
            <div className="mt-1 rounded border border-danger/40 bg-danger/5 px-2 py-1 text-[11px] leading-relaxed text-danger">
              {listError}
            </div>
          )}

          <div className="relative mt-2">
            <Field label="向量模型">
              <button
                type="button"
                disabled={!connected || listing || busy}
                onClick={() => {
                  // 已保存的配置还没读过列表：第一次点开就顺手读一次。
                  if (models === null) void loadModels();
                  else setMenuOpen((v) => !v);
                }}
                className="flex w-full cursor-pointer items-center gap-2 text-left font-mono text-[11px] disabled:cursor-not-allowed disabled:opacity-50"
              >
                <span
                  className={`min-w-0 flex-1 truncate ${
                    model ? "text-ink" : "text-muted/70"
                  }`}
                  data-tip={model && modelLabel !== model ? model : undefined}
                >
                  {model ? modelLabel : "读取模型后选择"}
                </span>
                <ChevronDown className="h-3 w-3 shrink-0 text-muted" />
              </button>
            </Field>
            {menuOpen && connected && models && (
              <PopMenu
                className="absolute left-0 top-full z-20 mt-1 w-full"
                onClose={() => setMenuOpen(false)}
                label="向量模型"
              >
                <div className="max-h-56 overflow-y-auto">
                  {models.length === 0 ? (
                    <div className="px-2.5 py-1.5 text-[11px] text-muted">
                      没读到模型。
                    </div>
                  ) : (
                    models.map((m) => {
                      const label = embeddingLabel(m.id);
                      return (
                        <PopMenuItem
                          key={m.id}
                          checked={m.id === model}
                          // 显示名和 ID 不同时，悬停仍能看到原始 ID。
                          title={label !== m.id ? m.id : undefined}
                          onClick={() => {
                            setModel(m.id);
                            setMenuOpen(false);
                          }}
                        >
                          {label}
                        </PopMenuItem>
                      );
                    })
                  )}
                </div>
              </PopMenu>
            )}
          </div>

          <div className="mt-2 flex items-center gap-2">
            <button
              type="button"
              onClick={() => {
                setConfirmingSave(true);
                setConfirmingRestore(false);
              }}
              disabled={!canSave}
              className="cursor-pointer rounded border border-accent px-2.5 py-1 text-[12px] text-accent hover:bg-accent-soft disabled:cursor-not-allowed disabled:opacity-50"
            >
              {busy ? "保存中…" : "保存修改"}
            </button>
          </div>

          {confirmingSave && (
            <div className="mt-2 rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] leading-relaxed text-danger">
              <div>
                保存会删除已有的向量数据（日常和深度记忆的索引都会删），
                <strong>记忆正文不会删除</strong>：之后按新模型在后台分批重算，
                完成前深度召回暂时按关键词匹配。
              </div>
              <div className="mt-1.5 flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => void save()}
                  disabled={busy}
                  className="cursor-pointer rounded bg-danger px-2.5 py-1 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  确认保存
                </button>
                <button
                  type="button"
                  onClick={() => setConfirmingSave(false)}
                  disabled={busy}
                  className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-ink hover:border-accent disabled:cursor-not-allowed disabled:opacity-50"
                >
                  取消
                </button>
              </div>
            </div>
          )}
        </>
      )}

      {notice && (
        <div className="mt-1 text-[11px] leading-relaxed text-muted">{notice}</div>
      )}

      {error && (
        <div className="mt-1.5 rounded border border-danger/40 bg-danger/5 px-2 py-1 text-[11px] leading-relaxed text-danger">
          {error}
        </div>
      )}

      {status && (
        <div className="mt-2 space-y-0.5 border-t border-line/60 pt-2 text-[11px] leading-relaxed text-muted">
          <div>
            待处理日常记忆 <strong className="text-ink">{status.pendingDaily}</strong> 条 ·
            待写入深度 <strong className="text-ink">{status.queuedDeepOps}</strong> 条 ·
            深度记忆 {status.deepActive} / {status.deepTotal} 条在召回里
          </div>
          <div>
            上次成功梦境：{fmt(status.lastDreamSuccessAt)}
            {" · "}上次维护：{fmt(status.lastMaintenanceAt)}
          </div>
          {status.lastError && (
            <div className="text-danger">最后一次 embedding 错误：{status.lastError}</div>
          )}
          {status.backfillRunning ? (
            <div>
              存量回填进行中：还剩 {status.backfillPending} 条旧日常记忆，每轮最多 50 条。
            </div>
          ) : (
            status.backfillPending > 0 && (
              <div className="flex items-center gap-2">
                <span>还有 {status.backfillPending} 条旧日常记忆没处理过。</span>
                <button
                  type="button"
                  onClick={() => void backfill()}
                  disabled={busy || (!ep && !status?.embeddingBuiltinAvailable)}
                  className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                >
                  开始回填
                </button>
              </div>
            )
          )}
        </div>
      )}
    </div>
  );
}

// ─────────────────────────── 深度AI ───────────────────────────

/** 和设置页「联网开关」、插件卡片同款的滑动开关。 */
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
      className={`relative h-5 w-9 shrink-0 cursor-pointer rounded-full border transition-colors disabled:cursor-not-allowed disabled:opacity-50 ${
        on ? "border-accent bg-accent" : "border-line bg-line/60"
      }`}
    >
      <span
        className={`absolute top-0.5 h-3.5 w-3.5 rounded-full bg-white shadow transition-all ${
          on ? "left-[18px]" : "left-0.5"
        }`}
      />
    </button>
  );
}

/**
 * 任务并行的上限对话框。
 *
 * 只在任务并行的详情里点「设置…」时出现。保存时把输入夹到 2–8；空的或不是
 * 数字就按当前值处理（等于没改）。Esc 用**捕获阶段**拦下并只关这一层——
 * 设置页自己的 Esc 监听在冒泡阶段（App 那边），这里先停掉就不会把整个设置
 * 一起关掉。
 */
function ParallelLimitDialog({
  current,
  onSave,
  onClose,
}: {
  current: number;
  onSave: (limit: number) => void;
  onClose: () => void;
}) {
  const [value, setValue] = useState(String(current));

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  function save() {
    const raw = value.trim();
    const n = raw === "" ? NaN : Number(raw);
    onSave(
      Number.isFinite(n) ? Math.min(8, Math.max(2, Math.trunc(n))) : current,
    );
  }

  return createPortal(
    <div
      className="dialog-backdrop fixed inset-0 z-[60] flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="dialog-card w-[320px] max-w-full rounded-xl border border-line bg-canvas p-4 shadow-2xl">
        <div className="text-[13px] font-medium">并行上限</div>
        <div className="mt-1 text-[11px] leading-relaxed text-muted">
          同时生成的会话数上限，所有会话合计。可填 2–8 的整数。
        </div>
        <input
          autoFocus
          value={value}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              save();
            }
          }}
          inputMode="numeric"
          placeholder="填 2-8 的整数"
          aria-label="并行上限"
          className="mt-2 w-full rounded border border-line bg-panel px-2.5 py-1.5 text-[12px] outline-none focus:border-accent"
        />
        <div className="mt-3 flex justify-end gap-2">
          <button
            type="button"
            onClick={onClose}
            className="cursor-pointer rounded border border-line px-3.5 py-1.5 text-[12px] text-ink hover:border-accent"
          >
            取消
          </button>
          <button
            type="button"
            onClick={save}
            className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90"
          >
            保存
          </button>
        </div>
      </div>
    </div>,
    document.body,
  );
}

/**
 * 深度AI 的激活状态，以及它独有的那几块：梦境、外部工具。
 *
 * 2026-10-28 用户把工作目录和本机工具（读写文件、跑命令、启动程序、操作窗口）
 * 挪进了**基础功能**，放进「通用设置」。这里不再重复那些说明；这一层现在只管
 * **项目、深度记忆、梦境、扩展（工具、插件）**。
 *
 * 2026-11-22 用户把标题行上的滑动开关换成了钥匙：默认未激活；点钥匙激活，
 * 状态改为「已激活」，钥匙换成带斜杠的钥匙，点它回到未激活。状态小字紧挨着
 * 「深度设置」标题，两个动作各有一个图标，整组只占一行。
 *
 * 状态旁边必须写清它放开的是什么，否则用户没法做这个决定。
 */
function DeepSection({
  deep,
  onChanged,
}: {
  deep: DeepState | null;
  onChanged: (d: DeepState) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 梦境详情：三条说明 + Embedding + 状态，默认收起。 */
  const [detailsOpen, setDetailsOpen] = useState(false);
  /** 工具按需加载的说明，默认收起。 */
  const [toolDetailsOpen, setToolDetailsOpen] = useState(false);
  /** 任务并行的说明和上限管理，默认收起。 */
  const [parallelDetailsOpen, setParallelDetailsOpen] = useState(false);
  /** 并行上限的小对话框开没开。 */
  const [limitOpen, setLimitOpen] = useState(false);

  // 这里原来有一段「扫一遍能启动的应用」的 `useEffect`（`apps` / `appsFailed` 两个
  // 状态 + `listLaunchableApps` 那一次扫描）。2026-10-17 连它要喂的那块界面一起删了，
  // 理由写在下面原来那块界面的位置上。

  // 每个操作都是「改一下 → 拿回完整状态 → 交给上层」。上层拿着它控制别处的显隐，
  // 所以这里不能只更新自己那一小块。
  async function run(fn: () => Promise<DeepState>) {
    setBusy(true);
    setError(null);
    try {
      onChanged(await fn());
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  if (!deep) {
    return (
      <div>
        <PaneHeading
          title="深度设置"
          desc="默认未激活；激活后项目、深度记忆、梦境和扩展（工具、插件）属于这里；文件工具在通用设置。"
        />
        <div className="rounded-lg border border-line/60 bg-panel/50 px-3 py-2.5 text-[11px] text-muted">
          没读到状态。重开一下应用试试。
        </div>
      </div>
    );
  }

  // 工具按需加载的界面只有一个开关；开着时具体走「自动」还是「完全」，
  // 在详情里用两段按钮选，关着时那一段不出现。
  const toolLoadingOn = deep.toolLoading !== "off";

  return (
    <div>
      {/* 2026-11-15 用户要求：总开关挪到「深度设置」这一行，「深度AI」这个词去掉。
          2026-11-22 再改：滑动开关换成钥匙，状态小字紧挨标题；激活和取消激活
          各有一个图标，和标题在同一行。 */}
      <PaneHeading
        title="深度设置"
        desc="默认未激活；激活后项目、深度记忆、梦境和扩展（工具、插件）属于这里；文件工具在通用设置。"
        action={
          <span className="flex items-center gap-1.5">
            <span
              className={`text-[11px] ${deep.enabled ? "text-accent" : "text-muted"}`}
            >
              {deep.enabled ? "已激活" : "未激活"}
            </span>
            <button
              onClick={() => void run(() => api.setDeepEnabled(!deep.enabled))}
              disabled={busy}
              className="flex size-5 cursor-pointer items-center justify-center rounded text-muted transition-colors hover:bg-hover hover:text-ink disabled:cursor-default disabled:opacity-40"
              data-tip={deep.enabled ? "取消激活，回到未激活" : "激活深度设置"}
              aria-label={deep.enabled ? "取消激活" : "激活深度设置"}
            >
              {deep.enabled ? (
                <KeyOffIcon className="h-4 w-4" />
              ) : (
                <KeyIcon className="h-4 w-4" />
              )}
            </button>
          </span>
        }
      />

      <div className="mb-3 text-[11px] leading-relaxed text-muted">
        {deep.enabled ? (
          <>
            已激活：项目、<strong className="text-ink">深度记忆</strong>、梦境和
            <strong className="text-ink">扩展（工具、插件）</strong>都已开放。
            本机文件工具在「通用设置 → 工作目录」里配，不受激活状态影响。
          </>
        ) : (
          <>
            未激活：项目和扩展（工具、插件）不可用，深度记忆不参与对话，也不跑梦境。
            {/* 「不参与对话」是**必须说的**：用户 2026-10-16 定的隐藏机制，
                他没看到任何相关内容时，得能明白这是设计而不是坏了。 */}
            点标题旁的钥匙激活。本机文件工具是基础功能，照常可用。
          </>
        )}
      </div>

      {/* ── 未激活时：只留标题行旁的钥匙 ──
          没激活，界面上不展示任何深度AI 独有的功能。工作目录和「模型需支持工具
          调用」已经挪去通用设置（基础功能），这里只剩做梦和外部工具，跟着激活状态收起。 */}
      {deep.enabled && (
        <div className="space-y-4">
          {/* ── 原来这里有一块「能启动的应用」（只读名单 + 三种状态 + 一段说明）──
              2026-10-17 用户要求整个删掉，原话：「这个怎么能给用户看呢，不合理，且影响
              美观」。名单是 Kivai 从开始菜单里扫出来的**内部事实**（`deep/launch.rs`），
              摆进设置面板既没人要看，又把这一栏撑得又长又杂。

              它当初在这儿有个理由（模型只认名字，用户看不到名单就只能靠猜），删掉之后
              那个理由**没有被解决，是被接受了**：想知道它能启动什么，只能自己说个名字
              试试——这是明说了的代价，跟删梦境日志那次同一个取向。

              它当时还兼着「每次启动都弹确认、框里摆出路径」那个承诺的一半——2026-10-17
              用户把这一类改成**直接放行**之后，那一半也不存在了：启动不再弹框。守住的是
              另一头：只认开始菜单里的名字、路径和命令宿主一律拒（`launch.rs`），
              所以放行不等于「什么都能启动」。后端一条没动：`kivai_launch_app`、
              `scan_apps`、`launch::scan_start_menu` 照旧，只是不再往界面上摆名单。 */}

          {/* ── 梦境 ── */}
          <div className="rounded-lg border border-line/60 bg-panel/60 px-3 py-2.5">
            <div className="flex items-center gap-2">
              <span className="text-[13px] font-medium">梦境</span>
              <span
                className={`rounded px-1.5 text-[11px] ${
                  deep.dreaming ? "bg-accent-soft text-accent" : "bg-line/60 text-muted"
                }`}
              >
                {deep.dreaming ? "开着" : "关着"}
              </span>
              <span className="flex-1" />
              <DetailsButton
                open={detailsOpen}
                onToggle={() => setDetailsOpen((v) => !v)}
              />
              <Switch
                on={deep.dreaming}
                disabled={busy}
                onChange={(on) => void run(() => api.setDreaming(on))}
                tip={deep.dreaming ? "关掉梦境" : "打开梦境"}
              />
            </div>

            <div className="mt-1 text-[11px] leading-relaxed text-muted">
              后台把反复提到的内容沉淀为
              <strong className="text-ink">深度记忆</strong>
              （隐藏）。关掉只停止更新，
              <strong className="text-ink">记忆还在</strong>。
            </div>

            {/* 详情默认收起：三条完整说明放在里面，主界面只留一句。
                用户 2026-10-17 把措辞钉死了：关梦境 ≠ 封存。只关了梦境却写成
                「深度记忆停了」的话，他会以为那一层没了，而它其实还在对话里。

                2026-11-15 用户要求 Embedding 和「待处理/上次梦境/上次维护」那些
                状态也归到梦境详情里——它们本来就都是梦境的配套，收起时一并隐藏。 */}
            {detailsOpen && (
              <>
                <div className="mt-1 space-y-1 rounded border border-line/60 bg-line/10 px-2 py-1.5 text-[11px] leading-relaxed text-muted">
                  <div>只动深度记忆这一层；本地模型也能跑。</div>
                  <div>
                    合并与淘汰<strong className="text-ink">直接生效、不可回退</strong>；
                    深度记忆不显示、不能直接改。改面板里对应的日常记忆，会在下次
                    整理时同步过去。
                  </div>
                  <div>
                    关梦境只停止更新，<strong className="text-ink">记忆还在</strong>；
                    要封存（连对话也不用）就关总开关。
                  </div>
                </div>
                {/* EmbeddingSection 自带状态区（待处理日常记忆、上次成功梦境、
                    上次维护、回填），所以挪进来这一块就全在三层里了。 */}
                <EmbeddingSection />
              </>
            )}
          </div>

          {/* ── 工具按需加载 ──
              2026-11-12 按用户要求排在梦境这一块后面；2026-11-15 Embedding 收进
              梦境详情之后，它直接接在梦境下面。
              只影响请求里带不带工具声明，不改任何权限：没加载的工具「调不到」，
              但即使加载了也仍然要过权限档、工作目录和确认闸门。 */}
          <div className="rounded-lg border border-line/60 bg-panel/60 px-3 py-2.5">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-[13px] font-medium">工具按需加载</span>
              <span
                className={`rounded px-1.5 text-[11px] ${
                  toolLoadingOn
                    ? "bg-accent-soft text-accent"
                    : "bg-line/60 text-muted"
                }`}
              >
                {toolLoadingOn ? "开着" : "关着"}
              </span>
              <span className="flex-1" />
              <DetailsButton
                open={toolDetailsOpen}
                onToggle={() => setToolDetailsOpen((v) => !v)}
              />
              <Switch
                on={toolLoadingOn}
                disabled={busy}
                onChange={(on) =>
                  void run(() =>
                    api.setToolLoading(
                      on
                        ? deep.toolLoading === "off"
                          ? "auto"
                          : deep.toolLoading
                        : "off",
                    ),
                  )
                }
                tip={toolLoadingOn ? "关掉工具按需加载" : "打开工具按需加载"}
              />
            </div>
            {/* 说明默认收起（2026-11-15 用户要求），只留标题、徽标和开关。
                「自动 / 完全」只在开着的时候才有意义，所以放在详情里、且只在
                开启时出现；用和「字号大小」同款的两段按钮，不用原生下拉框。 */}
            {toolDetailsOpen && (
              <div className="mt-1 space-y-1.5 rounded border border-line/60 bg-line/10 px-2 py-1.5 text-[11px] leading-relaxed text-muted">
                <div>
                  <strong className="text-ink">关闭</strong>：所有工具说明始终全部带上。
                  <strong className="text-ink">开启 · 自动</strong>（默认）：工具说明
                  超过上下文的 10%，或工具数到 20 时，只常驻常用工具，其余先加载再用。
                  <strong className="text-ink">开启 · 完全</strong>：始终按需加载。
                  只改变发给模型哪些工具说明，不改变权限。
                </div>
                {toolLoadingOn && (
                  <div className="flex flex-wrap items-center gap-2 border-t border-line/60 pt-1.5">
                    <span>加载方式</span>
                    <div
                      role="group"
                      aria-label="加载方式"
                      className="inline-flex rounded-lg border border-line bg-panel/60 p-0.5"
                    >
                      {(
                        [
                          ["auto", "自动"],
                          ["on", "完全"],
                        ] as const
                      ).map(([id, label]) => {
                        const selected = deep.toolLoading === id;
                        return (
                          <button
                            key={id}
                            type="button"
                            onClick={() => void run(() => api.setToolLoading(id))}
                            disabled={busy}
                            aria-pressed={selected}
                            className={`min-w-12 cursor-pointer rounded-md px-2.5 py-0.5 text-[12px] text-ink disabled:cursor-not-allowed disabled:opacity-50 ${
                              selected ? "bg-selected" : "hover:bg-hover"
                            }`}
                          >
                            {label}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}
                {!deep.enabled && (
                  <div>
                    深度AI 未激活时这一项不生效，可用的工具说明会全部带上；激活后按这里
                    选的档位运行。
                  </div>
                )}
              </div>
            )}
          </div>

          {/* ── 任务并行 ──
              2026-11-15 定：深度AI 独有，默认关，关闭 = 上限 1（和以前完全一样）。
              分组看**有效工作目录**：项目会话按项目目录，未分组会话全部共用
              设置里的全局工作目录；没有可用目录的也同属一组。同组同时只跑一轮，
              不同组可以并行，总数不超过这里设的上限。

              同日用户要求：名字从「会话并行」改成「任务并行」；外面的上限下拉框
              去掉，打开默认 3；上限只能进详情、点「设置…」在弹出的小框里改。 */}
          <div className="rounded-lg border border-line/60 bg-panel/60 px-3 py-2.5">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-[13px] font-medium">任务并行</span>
              <span
                className={`rounded px-1.5 text-[11px] ${
                  deep.parallelEnabled
                    ? "bg-accent-soft text-accent"
                    : "bg-line/60 text-muted"
                }`}
              >
                {deep.parallelEnabled ? "开着" : "关着"}
              </span>
              <span className="flex-1" />
              <DetailsButton
                open={parallelDetailsOpen}
                onToggle={() => setParallelDetailsOpen((v) => !v)}
              />
              <Switch
                on={deep.parallelEnabled}
                disabled={busy}
                onChange={(on) =>
                  void run(() => api.setParallel(on, deep.parallelLimit))
                }
                tip={deep.parallelEnabled ? "关掉任务并行" : "打开任务并行"}
              />
            </div>
            {parallelDetailsOpen && (
              <div className="mt-1 space-y-1.5 rounded border border-line/60 bg-line/10 px-2 py-1.5 text-[11px] leading-relaxed text-muted">
                <div>
                  <strong className="text-ink">关着 = 同时只跑一轮</strong>
                  ，和以前完全一样。打开后，同一工作目录的会话排队（未分组会话共用
                  「通用设置」里那个工作目录），不同目录的会话可以同时生成；上限是
                  <strong className="text-ink">所有会话加起来</strong>的同时生成数，
                  不是每个目录各一份。调低上限或关掉它都不会打断已经在跑的轮次，
                  只影响新的轮次。
                </div>
                <div className="flex flex-wrap items-center gap-2 border-t border-line/60 pt-1.5">
                  <span>
                    并行上限：<strong className="text-ink">{deep.parallelLimit}</strong> 个
                  </span>
                  <button
                    type="button"
                    onClick={() => setLimitOpen(true)}
                    disabled={busy}
                    className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    设置…
                  </button>
                  {/* 关着也能预设上限，但要说清现在不生效，免得读成「已经允许 N 个并行」。 */}
                  {!deep.parallelEnabled && (
                    <span>开关关着时不生效，打开后按这个值运行</span>
                  )}
                </div>
              </div>
            )}
          </div>

          {limitOpen && (
            <ParallelLimitDialog
              current={deep.parallelLimit}
              onClose={() => setLimitOpen(false)}
              onSave={(limit) => {
                setLimitOpen(false);
                // 开关关着时只存值，不会顺带把并行打开。
                void run(() => api.setParallel(deep.parallelEnabled, limit));
              }}
            />
          )}

          {/* ── 外部工具（MCP）──
              2026-10-25 起有了管理窗口（开元工具「开元工具 → MCP → MCP 服务器」），但
              **真值仍然是 `mcp.json`**：窗口只是它的编辑器。2026-11-01 起本地服务器改成
              「一台服务器一张插件卡」；2026-11-23 起总开关取消，每台远端服务器可以在
              窗口里单独启停。设置里只指路 + 报路径，不再摆第二套表单。 */}
          <div className="rounded-lg border border-line/60 bg-panel/60 px-3 py-2.5">
            <span className="text-[13px] font-medium">外部工具（MCP）</span>
            <div className="mt-1 text-[11px] leading-relaxed text-muted">
              「扩展 → 工具 → 开元工具 → MCP → MCP 配置」窗口管远端
              HTTP 服务器的添加、编辑、删除、测试和启停；本地 stdio 服务器是插件，内置的在「扩展 →
              插件 → 开元插件 → MCP」，用户装的在「扩展 → 插件 → 自建插件 → MCP（自建）」，
              用卡片上的开关控制下一轮是否启动。深度AI 开着时，输入框「＋ →
              添加 → MCP 提示词」会先列出已启用的服务器，点开某台才读取它的提示词，填进输入框再编辑。
              配置文件在：
              <div className="mt-0.5 selectable break-all font-mono text-[11px] text-ink">
                {deep.mcpConfigPath}
              </div>
            </div>
          </div>
        </div>
      )}

      {error && (
        <div className="mt-2 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
          {error}
        </div>
      )}
    </div>
  );
}

// ─────────────── 图像 / 视频 / 配音 / 语音识别 / 文字识别模型 ───────────────

/**
 * 图像模型、视频模型、配音模型、云端语音识别模型和文字识别模型，
 * **一个用途一张卡片**（2026-11-08 用户定；文字识别 2026-12-12 加）。
 *
 * 图像/视频/配音不是「生成按钮」，是给对话模型用的**工具后端**：对话模型判断
 * 这一轮需要画图、改图、做视频或配音时才调用；没配就没有那个工具，对话模型直接回答。
 *
 * 配音这张卡片管**用哪个配音提供方（云端模型 / 本地插件）**、当前音色、「其他」里
 * 按提供方分组的角色音色，以及唯一的「试听」按钮；云端和本地可以同时存在，多角色
 * 配音时由模型按角色挑，清单不进工具 schema。
 *
 * 语音识别这张卡片管**语音识别用哪个模型**：本地语音识别插件（走普通扩展）和
 * 云端语音转写都在这里选，接口协议（OpenAI 兼容 / DashScope 原生 / 自动）和
 * 「测试」按钮也在这。
 *
 * 文字识别这张卡片同样管**文字识别用哪个提供方**：本机识别包和云端视觉模型都
 * 在这里选（云端复用 `/chat/completions`），没有总开关——配了哪个就用哪个，
 * 本机优先，也可以在卡片里显式切换。
 *
 * 只列 OpenAI 兼容接入点（Ollama 原生没有这些接口）。视频走通用的异步任务
 * 接口，**不按模型名或服务商拦**：配了不兼容的接口时，失败由工具交回对话模型，
 * 比在设置页猜供应商更诚实。语音按模型名过滤，见 `MediaRow` 的 `kinds`。
 */
function MediaSection({
  endpoints,
  voice,
  ocr,
  sessionId,
  focusMedia,
  onVoiceChanged,
  onOcrChanged,
}: {
  endpoints: Endpoint[];
  /** 语音输入现状：本地 / 云端提供方、当前使用哪一个、开关状态。 */
  voice: VoiceStatus | null;
  /** 文字识别现状：本机 / 云端提供方、当前使用哪一个。 */
  ocr: OcrStatus | null;
  /** 当前会话：项目里的本地语音插件要按它解析来源。 */
  sessionId: string | null;
  /** 进来时要默认展开并滚到的卡片。 */
  focusMedia: "audio" | null;
  /** 语音模型、协议或提供方改了之后让 App 重读语音状态。 */
  onVoiceChanged: () => void;
  /** 文字识别的云端模型或提供方改了之后让 App 重读识别状态。 */
  onOcrChanged: () => void;
}) {
  const [state, setState] = useState<MediaState | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 「测试」的结果。改模型/协议后清掉，免得显示上一次的结论。 */
  const [test, setTest] = useState<{ ok: boolean; text: string } | null>(null);
  const [testing, setTesting] = useState(false);
  /** 语音输入提供方管理（本地插件授权 / 切换、刷新）。 */
  const [voiceBusyId, setVoiceBusyId] = useState<string | null>(null);
  const [voiceRefreshing, setVoiceRefreshing] = useState(false);
  const [voiceError, setVoiceError] = useState<string | null>(null);
  /** 文字识别提供方管理（本机插件授权 / 切换、刷新、测试识别）。 */
  const [ocrBusyId, setOcrBusyId] = useState<string | null>(null);
  const [ocrRefreshing, setOcrRefreshing] = useState(false);
  const [ocrTesting, setOcrTesting] = useState(false);
  const [ocrTestResult, setOcrTestResult] = useState<OcrTestResult | null>(null);
  const [ocrTestError, setOcrTestError] = useState<string | null>(null);
  const [ocrError, setOcrError] = useState<string | null>(null);
  /** 配音提供方 + 当前音色配置（云端 + 本地插件统一的一份状态）。 */
  const [speech, setSpeech] = useState<SpeechState | null>(null);
  const [speechBusyId, setSpeechBusyId] = useState<string | null>(null);
  const [speechError, setSpeechError] = useState<string | null>(null);
  /** 试听结果：带一段可试听的 data URL。全界面只有这一处试听。 */
  const [speechPreview, setSpeechPreview] = useState<SpeechPreview | null>(null);
  const [speechPreviewError, setSpeechPreviewError] = useState<string | null>(null);
  const [speechPreviewing, setSpeechPreviewing] = useState(false);
  /** 角色音色自动保存的串行队列：同一时间只发一个写请求，避免响应乱序覆盖。 */
  const speechSaveChain = useRef<Promise<void>>(Promise.resolve());

  // 接入点被删/改协议之后，快照要跟着变回「没配」。列表是本地数据，重取不花钱。
  useEffect(() => {
    setTest(null);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    void api
      .getMediaState()
      .then(setState)
      .catch((e) => setError(errText(e)));
  }, [endpoints]);

  async function reloadSpeech() {
    try {
      setSpeech(await api.getSpeechState(sessionId));
      setSpeechError(null);
    } catch (e) {
      setSpeechError(errText(e));
    }
  }

  useEffect(() => {
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    void reloadSpeech();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sessionId, endpoints]);

  async function run(fn: () => Promise<MediaState>) {
    setBusy(true);
    setError(null);
    setTest(null);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    try {
      setState(await fn());
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  /** 配音相关的写操作统一走这里：刷新状态、清掉上一次试听结果。 */
  async function speechAction(id: string, fn: () => Promise<SpeechState>) {
    setSpeechBusyId(id);
    setSpeechError(null);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    try {
      setSpeech(await fn());
    } catch (e) {
      setSpeechError(errText(e));
    } finally {
      setSpeechBusyId(null);
    }
  }

  async function refreshSpeechPlugins() {
    setSpeechBusyId("__rescan__");
    setSpeechError(null);
    try {
      setSpeech(await api.speechRescan(sessionId));
      setSpeechPreview(null);
      setSpeechPreviewError(null);
    } catch (e) {
      setSpeechError(errText(e));
    } finally {
      setSpeechBusyId(null);
    }
  }

  /** 授权本地配音插件（`voice.output`）并顺手把它开启。 */
  async function approveSpeech(extensionId: string) {
    setSpeechBusyId(extensionId);
    setSpeechError(null);
    try {
      await api.extensionCapabilityApprove(
        sessionId,
        extensionId,
        ["voice.output"],
        "always",
      );
      setSpeech(await api.speechRescan(sessionId));
      setSpeechPreview(null);
      setSpeechPreviewError(null);
    } catch (e) {
      setSpeechError(errText(e));
    } finally {
      setSpeechBusyId(null);
    }
  }

  async function setSpeechCurrent(current: CurrentVoice) {
    await speechAction("__current__", () =>
      api.speechSetCurrent(sessionId, current),
    );
  }

  /** 选了某个插件清单里的自带音色：当前提供方不是它时先切过去。 */
  async function pickSpeechBuiltin(providerId: string, voice: string) {
    setSpeechBusyId("__current__");
    setSpeechError(null);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    try {
      if (speech?.activeProviderId !== providerId) {
        await api.speechSetProvider(sessionId, providerId);
      }
      setSpeech(
        await api.speechSetCurrent(sessionId, { kind: "auto", voice }),
      );
    } catch (e) {
      setSpeechError(errText(e));
    } finally {
      setSpeechBusyId(null);
    }
  }

  async function saveSpeechVoice(
    id: string | null,
    provider: string,
    label: string,
    voice: string,
  ) {
    // 自动保存由每行防抖/失焦触发，串行排队；不走 speechBusyId，
    // 避免保存期间禁用输入框导致失焦和打断继续打字。
    // 保存失败交给 SpeechVoiceEditor 在角色框下方显示，不挂到提供方区块。
    const run = speechSaveChain.current.then(async () => {
      setSpeech(await api.speechSaveVoice(sessionId, id, provider, label, voice));
      setSpeechError(null);
      setSpeechPreview(null);
      setSpeechPreviewError(null);
    });
    speechSaveChain.current = run.catch(() => {});
    await run;
  }

  async function removeSpeechVoice(id: string) {
    await speechAction("__voices__", () =>
      api.speechRemoveVoice(sessionId, id),
    );
  }

  /** 克隆音色的增删改失败时把原因交给编辑器内联显示；成功返回 null。 */
  async function cloneSpeechVoice(
    provider: string,
    label: string,
    path: string,
  ): Promise<string | null> {
    setSpeechBusyId("__clone__");
    setSpeechError(null);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    try {
      setSpeech(await api.speechCloneVoice(sessionId, provider, label, path));
      return null;
    } catch (e) {
      const msg = errText(e);
      setSpeechError(msg);
      return msg;
    } finally {
      setSpeechBusyId(null);
    }
  }

  async function renameClonedVoice(
    provider: string,
    voice: string,
    label: string,
  ): Promise<string | null> {
    setSpeechBusyId("__clone__");
    setSpeechError(null);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    try {
      setSpeech(
        await api.speechRenameClonedVoice(sessionId, provider, voice, label),
      );
      return null;
    } catch (e) {
      const msg = errText(e);
      setSpeechError(msg);
      return msg;
    } finally {
      setSpeechBusyId(null);
    }
  }

  async function deleteClonedVoice(
    provider: string,
    voice: string,
  ): Promise<string | null> {
    setSpeechBusyId("__clone__");
    setSpeechError(null);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    try {
      setSpeech(
        await api.speechDeleteClonedVoice(sessionId, provider, voice),
      );
      return null;
    } catch (e) {
      const msg = errText(e);
      setSpeechError(msg);
      return msg;
    } finally {
      setSpeechBusyId(null);
    }
  }

  /** 试听：和正式生成走完全相同的当前音色解析，固定文本合成，不落盘。 */
  async function runSpeechPreview() {
    setSpeechPreviewing(true);
    setSpeechPreview(null);
    setSpeechPreviewError(null);
    try {
      setSpeechPreview(await api.previewSpeech(sessionId));
    } catch (e) {
      setSpeechPreviewError(errText(e));
    } finally {
      setSpeechPreviewing(false);
    }
  }

  /** 只有云端语音有协议；改完让语音状态跟着重读。 */
  async function pickProtocol(protocol: AsrProtocol) {
    await run(() => api.setAudioAsrProtocol(protocol));
    onVoiceChanged();
  }

  /** 用内置短语音走一遍真实链路。会带接入点的 Key 真发一次请求。 */
  async function runTest() {
    setTesting(true);
    setTest(null);
    setError(null);
    try {
      const result = await api.voiceTestCloud();
      setTest({
        ok: true,
        text: result.text
          ? `连接正常 · ${result.elapsedMs}ms · 返回「${result.text}」`
          : `连接正常 · ${result.elapsedMs}ms · 未返回文字`,
      });
    } catch (e) {
      setTest({ ok: false, text: errText(e) });
    } finally {
      setTesting(false);
    }
  }

  /** 语音输入：重新扫一遍语音插件。 */
  async function refreshVoicePlugins() {
    setVoiceRefreshing(true);
    setVoiceError(null);
    try {
      await api.voiceRescan(sessionId);
      onVoiceChanged();
    } catch (e) {
      setVoiceError(errText(e));
    } finally {
      setVoiceRefreshing(false);
    }
  }

  /** 语音输入：显式切换本地 / 云端提供方。 */
  async function useVoiceProvider(providerId: string) {
    setVoiceBusyId(providerId);
    setVoiceError(null);
    try {
      await api.voiceSelectProvider(sessionId, providerId);
      onVoiceChanged();
    } catch (e) {
      setVoiceError(errText(e));
    } finally {
      setVoiceBusyId(null);
    }
  }

  /** 语音输入：授权本地语音插件（`voice.input`）并顺手把它开启。 */
  async function approveVoice(extensionId: string) {
    setVoiceBusyId(extensionId);
    setVoiceError(null);
    try {
      // 授权会上锁到清单哈希；`extension_capability_approve` 同时把插件打开。
      await api.extensionCapabilityApprove(
        sessionId,
        extensionId,
        ["voice.input"],
        "always",
      );
      await api.voiceRescan(sessionId);
      onVoiceChanged();
    } catch (e) {
      setVoiceError(errText(e));
    } finally {
      setVoiceBusyId(null);
    }
  }

  /** 文字识别：重新扫一遍识别插件，并丢掉已载入的本机模型。 */
  async function refreshOcrPlugins() {
    setOcrRefreshing(true);
    setOcrError(null);
    setOcrTestResult(null);
    setOcrTestError(null);
    try {
      await api.ocrRescan();
      onOcrChanged();
    } catch (e) {
      setOcrError(errText(e));
    } finally {
      setOcrRefreshing(false);
    }
  }

  /** 文字识别：显式切换本机 / 云端提供方。 */
  async function useOcrProvider(providerId: string) {
    setOcrBusyId(providerId);
    setOcrError(null);
    setOcrTestResult(null);
    setOcrTestError(null);
    try {
      await api.ocrSelectProvider(providerId);
      onOcrChanged();
    } catch (e) {
      setOcrError(errText(e));
    } finally {
      setOcrBusyId(null);
    }
  }

  /** 文字识别：授权本机识别插件（`ocr.text`）并顺手把它开启。 */
  async function approveOcr(extensionId: string) {
    setOcrBusyId(extensionId);
    setOcrError(null);
    try {
      // 授权会上锁到清单哈希；`extension_capability_approve` 同时把插件打开。
      await api.extensionCapabilityApprove(
        sessionId,
        extensionId,
        ["ocr.text"],
        "always",
      );
      await api.ocrRescan();
      onOcrChanged();
    } catch (e) {
      setOcrError(errText(e));
    } finally {
      setOcrBusyId(null);
    }
  }

  /** 文字识别：用户亲手挑一张图，用当前提供方识别一次。不写库、不交给模型。 */
  async function testOcrImage() {
    setOcrTestError(null);
    try {
      const picked = await open({
        multiple: false,
        title: "选择要识别的图片",
        filters: [
          {
            name: "图片",
            extensions: ["png", "jpg", "jpeg", "gif", "webp", "bmp"],
          },
        ],
      });
      const path = typeof picked === "string" ? picked : (picked?.[0] ?? null);
      if (!path) return;
      setOcrTesting(true);
      setOcrTestResult(null);
      setOcrTestResult(await api.ocrTestImage(path));
    } catch (e) {
      setOcrTestError(errText(e));
    } finally {
      setOcrTesting(false);
    }
  }

  if (!state) {
    return (
      <div className="rounded-lg border border-line/60 bg-panel/50 px-3 py-2.5 text-[11px] text-muted">
        图像 / 视频 / 配音 / 语音识别 / 文字识别模型：没读到状态。重开一下应用试试。
      </div>
    );
  }

  // 对话协议和媒体接口是两条线：除了 Ollama 原生（没有这些 HTTP 接口），
  // 其余服务商都能选。方舟的 Responses 接入点就是靠这一条才能挂 Seedance。
  const mediaEndpoints = endpoints.filter((ep) => ep.protocol !== "ollama");

  // 语音输入提供方（本地插件 / 云端）。
  const voiceProviders = voice?.providers ?? [];
  const voiceLocal = voiceProviders.filter((p) => p.kind === "localPlugin");
  const voiceCloud = voiceProviders.find((p) => p.kind === "cloud") ?? null;

  // 文字识别提供方（本机插件 / 云端视觉模型）。
  const ocrProviders = ocr?.providers ?? [];
  const ocrLocal = ocrProviders.filter((p) => p.kind === "localPlugin");
  const ocrCloud = ocrProviders.find((p) => p.kind === "cloud") ?? null;
  const ocrActive = ocrProviders.find((p) => p.active) ?? null;

  return (
    <div className="space-y-3">
      {mediaEndpoints.length === 0 && (
        <div className="rounded-lg border border-line/60 bg-panel/60 px-3 py-2.5 text-[11px] leading-relaxed text-muted">
          还没有可以给媒体模型用的服务商。Ollama 原生接入点没有图像、视频、配音和
          语音识别接口，先去上面添加一个 HTTP 服务商。
        </div>
      )}

      <MediaCard
        title="图像模型"
        hint="画图、改图时由对话模型调用；不设置就不生成。"
      >
        <MediaRow
          role="image"
          info={state.image}
          endpoints={mediaEndpoints}
          busy={busy}
          onPick={(endpointId, model) =>
            void run(() => api.setMediaModel("image", endpointId, model))
          }
          onClear={() => void run(() => api.setMediaModel("image", null, null))}
        />
      </MediaCard>

      <MediaCard
        title="视频模型"
        hint="文生视频 / 图生视频；每次生成前确认。"
      >
        <MediaRow
          role="video"
          info={state.video}
          endpoints={mediaEndpoints}
          busy={busy}
          onPick={(endpointId, model) =>
            void run(() => api.setMediaModel("video", endpointId, model))
          }
          onClear={() => void run(() => api.setMediaModel("video", null, null))}
        />
      </MediaCard>

      <MediaCard
        title="配音模型"
        hint="配音、朗读时调用；每次生成前确认。"
        badge={
          state.speech.model && !state.speech.model.verified ? (
            <span
              className="rounded bg-hover px-1.5 py-0.5 text-[10px] text-muted"
              data-tip="手动填写的模型名不在模型服务商的模型目录里；能不能合成以实际调用为准。"
            >
              未验证
            </span>
          ) : null
        }
      >
        <MediaRow
          role="speech"
          info={state.speech.model}
          endpoints={mediaEndpoints}
          busy={busy}
          emptyLabel="未设置（不生成配音）"
          clearLabel="改回不生成配音"
          allowManual
          allowShowAll={false}
          onPick={(endpointId, model, verified) =>
            void run(async () => {
              const next = await api.setMediaModel(
                "speech",
                endpointId,
                model,
                verified,
              );
              await reloadSpeech();
              return next;
            })
          }
          onClear={() =>
            void run(async () => {
              const next = await api.setMediaModel("speech", null, null);
              await reloadSpeech();
              return next;
            })
          }
        />

        {state.speech.model && (
          <div className="mt-2.5 flex flex-wrap items-center gap-2">
            <span className="shrink-0 text-[11px] text-muted">接口协议</span>
            <select
              value={state.speech.protocol}
              onChange={(e) =>
                void run(() =>
                  api.setSpeechProtocol(e.target.value as AsrProtocol),
                )
              }
              disabled={busy}
              className="cursor-pointer rounded border border-line bg-transparent px-2 py-1 text-[12px] outline-none hover:border-accent focus:border-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              <option value="auto">自动</option>
              <option value="openai">OpenAI 兼容</option>
              <option value="dashscope">DashScope 原生</option>
            </select>
          </div>
        )}

        <div className="mt-2.5 rounded border border-line/60 bg-canvas/40 p-2.5">
          <div className="flex items-center justify-between gap-2">
            <span className="text-[11px] text-muted">配音提供方</span>
            <button
              type="button"
              onClick={() => void refreshSpeechPlugins()}
              disabled={speechBusyId !== null}
              data-tip="重新扫描本地配音插件并释放已载入的引擎"
              className="flex shrink-0 cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-muted hover:bg-hover hover:text-ink disabled:cursor-default disabled:opacity-60"
            >
              <RefreshIcon className="h-3 w-3" />
              {speechBusyId === "__rescan__" ? "刷新中…" : "刷新插件"}
            </button>
          </div>
          {!speech ? (
            <div className="mt-1.5 text-[11px] text-muted">
              {speechError ?? "读取中…"}
            </div>
          ) : (
            <>
              {(() => {
                const cloudProvider =
                  speech.providers.find((p) => p.kind === "cloud") ?? null;
                return cloudProvider ? (
                  <div className="mt-1.5 flex items-start justify-between gap-3">
                    <div className="min-w-0">
                      <div className="flex items-center gap-2 text-[12px] text-ink">
                        <span className="truncate">{cloudProvider.name}</span>
                        <span className="shrink-0 rounded bg-hover px-1.5 py-0.5 text-[10px] text-muted">
                          {cloudProvider.available ? "可用" : "不可用"}
                        </span>
                        {cloudProvider.active && (
                          <span className="shrink-0 rounded bg-accent-soft px-1.5 py-0.5 text-[10px] font-medium text-accent">
                            使用中
                          </span>
                        )}
                      </div>
                      <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
                        {cloudProvider.available
                          ? (cloudProvider.detail ?? "已配置云端配音模型")
                          : cloudProvider.reason}
                      </div>
                    </div>
                  </div>
                ) : null;
              })()}
              <div className="mt-2 border-t border-line/40 pt-2">
                <LocalProviderBlock
                  providers={speech.providers.filter(
                    (p) => p.kind === "localPlugin",
                  )}
                  emptyText="还没有本地配音插件。到「扩展 → 插件」安装并授权「配音」后，这里会出现。"
                  readyText="本地配音插件已就绪；合成在本机完成，文本不出网。"
                  busyId={speechBusyId}
                  onApprove={(extensionId) => void approveSpeech(extensionId)}
                />
              </div>
              {speechError && (
                <div className="mt-1.5 selectable whitespace-pre-wrap break-words text-[11px] text-danger">
                  {speechError}
                </div>
              )}
            </>
          )}
        </div>

        {speech && (
          <SpeechVoiceEditor
            speech={speech}
            busy={busy || speechBusyId !== null}
            onSetCurrent={(current) => void setSpeechCurrent(current)}
            onPickBuiltin={(providerId, voice) =>
              void pickSpeechBuiltin(providerId, voice)
            }
            onSaveVoice={(id, provider, label, voice) =>
              saveSpeechVoice(id, provider, label, voice)
            }
            onRemoveVoice={(id) => void removeSpeechVoice(id)}
            onCloneVoice={(provider, label, path) =>
              cloneSpeechVoice(provider, label, path)
            }
            onRenameClonedVoice={(provider, voice, label) =>
              renameClonedVoice(provider, voice, label)
            }
            onDeleteClonedVoice={(provider, voice) =>
              deleteClonedVoice(provider, voice)
            }
            previewButton={
              <span className="inline-flex shrink-0" data-tip="试听">
                <button
                  type="button"
                  aria-label="试听"
                  onClick={() => void runSpeechPreview()}
                  disabled={
                    busy ||
                    speechBusyId !== null ||
                    speechPreviewing ||
                    !speech.available ||
                    !speech.resolved.ok
                  }
                  className="cursor-pointer rounded p-0.5 text-muted hover:bg-hover hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                >
                  <SpeakerIcon
                    className={`h-3.5 w-3.5 ${speechPreviewing ? "animate-pulse" : ""}`}
                  />
                </button>
              </span>
            }
            previewResult={
              <>
                {(speechPreview || speechPreviewError) && (
                  <div className="mt-1.5 flex flex-wrap items-center gap-2">
                    {speechPreview && (
                      <span className="flex items-center gap-1 text-[11px] text-muted">
                        <span className="selectable">
                          合成正常 · {speechPreview.elapsedMs}ms ·{" "}
                          {speechPreview.providerName}
                          {speechPreview.role
                            ? ` · 角色「${speechPreview.role}」`
                            : ""}{" "}
                          ·{" "}
                          {speechPreview.voiceLabel
                            ? `${speechPreview.voiceLabel}（${speechPreview.voice}）`
                            : speechPreview.voice}{" "}
                          · {speechPreview.format} ·{" "}
                          {(speechPreview.bytes / 1024).toFixed(0)} KB
                        </span>
                        <ResultCloseButton
                          onClose={() => {
                            setSpeechPreview(null);
                            setSpeechPreviewError(null);
                          }}
                        />
                      </span>
                    )}
                    {speechPreviewError && (
                      <span className="flex items-start gap-1 text-[11px] text-danger">
                        <span className="selectable whitespace-pre-wrap break-words">
                          {speechPreviewError}
                        </span>
                        <ResultCloseButton
                          onClose={() => {
                            setSpeechPreview(null);
                            setSpeechPreviewError(null);
                          }}
                        />
                      </span>
                    )}
                  </div>
                )}
                {speechPreview && (
                  <>
                    {speechPreview.warnings.length > 0 && (
                      <div className="mt-1 text-[11px] leading-relaxed text-muted">
                        {speechPreview.warnings.map((w, i) => (
                          <div key={i}>⚠ {w}</div>
                        ))}
                      </div>
                    )}
                    <audio
                      controls
                      src={speechPreview.audioDataUrl}
                      className="mt-2 h-9 w-full max-w-md"
                    />
                  </>
                )}
              </>
            }
          />
        )}

      </MediaCard>

      <MediaCard
        title="语音识别模型"
        hint="本地语音识别插件和云端语音转写。"
        autoOpen={focusMedia === "audio"}
        badge={
          state.audio && !state.audio.verified ? (
            <span
              className="rounded bg-hover px-1.5 py-0.5 text-[10px] text-muted"
              data-tip="手动填写的模型名不在模型服务商的模型目录里；能不能识别以实际调用为准。"
            >
              未验证
            </span>
          ) : null
        }
      >
        <div className="space-y-2.5">
          <MediaRow
            role="audio"
            info={state.audio}
            endpoints={mediaEndpoints}
            busy={busy}
            emptyLabel="未设置"
            clearLabel="改回不用云端语音"
            allowManual
            allowShowAll={false}
            onPick={(endpointId, model, verified) =>
              void run(() =>
                api.setMediaModel("audio", endpointId, model, verified),
              ).then(() => onVoiceChanged())
            }
            onClear={() =>
              void run(() => api.setMediaModel("audio", null, null)).then(
                () => onVoiceChanged(),
              )
            }
          />

          {/* 实时模型只接话筒那条 WebSocket 路，文件式转写（音频附件 / 工作区音频）
              用不了。这里只是提前提醒一句，真正的拒绝在后端工具层。 */}
          {state.audio?.model.toLowerCase().includes("realtime") && (
            <div className="text-[11px] leading-relaxed text-muted">
              实时模型只支持话筒边说边识别，不能转写音频文件（包括聊天里的音频附件）。要让模型转写音频文件，请换成文件式语音模型（如 qwen3-asr-flash）。
            </div>
          )}

          {/* 协议和「测试」只对配好的语音模型有意义。OpenAI 兼容的
              /audio/transcriptions 不是每家都有（阿里云百炼的兼容模式直接 404），
              所以让用户能选协议，并在录之前就能验证一次。 */}
          {state.audio && (
            <div className="flex flex-wrap items-center gap-2">
              <span className="shrink-0 text-[11px] text-muted">接口协议</span>
              <select
                value={state.audio.asrProtocol ?? "auto"}
                onChange={(e) =>
                  void pickProtocol(e.target.value as AsrProtocol)
                }
                disabled={busy}
                className="cursor-pointer rounded border border-line bg-transparent px-2 py-1 text-[12px] outline-none hover:border-accent focus:border-accent disabled:cursor-not-allowed disabled:opacity-50"
              >
                <option value="auto">自动</option>
                <option value="openai">OpenAI 兼容</option>
                <option value="dashscope">DashScope 原生</option>
              </select>
              <button
                onClick={() => void runTest()}
                disabled={busy || testing}
                className="cursor-pointer rounded border border-line px-2 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
              >
                {testing ? "测试中…" : "测试"}
              </button>
              {test && (
                <span
                  className={`flex items-start gap-1 text-[11px] leading-relaxed ${
                    test.ok ? "text-muted" : "text-danger"
                  }`}
                >
                  <span className="selectable whitespace-pre-wrap break-words">
                    {test.text}
                  </span>
                  <ResultCloseButton onClose={() => setTest(null)} />
                </span>
              )}
            </div>
          )}

          <div className="rounded border border-line/60 bg-canvas/40 p-2.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[11px] text-muted">语音识别提供方</span>
              <button
                type="button"
                onClick={() => void refreshVoicePlugins()}
                disabled={voiceRefreshing || !voice}
                data-tip="重新扫描语音插件"
                className="flex shrink-0 cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-muted hover:bg-hover hover:text-ink disabled:cursor-default disabled:opacity-60"
              >
                <RefreshIcon className="h-3 w-3" />
                {voiceRefreshing ? "刷新中…" : "刷新插件"}
              </button>
            </div>
            {!voice ? (
              <div className="mt-1.5 text-[11px] text-muted">
                正在读取语音状态…
              </div>
            ) : (
              <>
                {voiceCloud ? (
                  <div className="mt-1.5 flex items-start justify-between gap-3">
                    <div className="min-w-0">
                      <div className="flex items-center gap-2 text-[12px] text-ink">
                        <span className="truncate">{voiceCloud.name}</span>
                        <span className="shrink-0 rounded bg-hover px-1.5 py-0.5 text-[10px] text-muted">
                          {voiceCloud.available ? "可用" : "不可用"}
                        </span>
                        {voiceCloud.active && (
                          <span className="shrink-0 rounded bg-accent-soft px-1.5 py-0.5 text-[10px] font-medium text-accent">
                            使用中
                          </span>
                        )}
                      </div>
                      <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
                        {voiceCloud.available
                          ? (voiceCloud.detail ?? "已配置云端语音模型")
                          : voiceCloud.reason}
                      </div>
                    </div>
                    {voiceCloud.available && !voiceCloud.active && (
                      <button
                        type="button"
                        onClick={() => void useVoiceProvider(voiceCloud.id)}
                        disabled={voiceBusyId !== null}
                        className="shrink-0 cursor-pointer rounded-md border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-default disabled:opacity-60"
                      >
                        {voiceBusyId === voiceCloud.id
                          ? "切换中…"
                          : "使用这个"}
                      </button>
                    )}
                  </div>
                ) : null}
                <div className="mt-2 border-t border-line/40 pt-2">
                  <LocalProviderBlock
                    providers={voiceLocal}
                    emptyText="还没有本地语音识别插件。到「扩展 → 插件」安装并开启后，这里会出现。"
                    readyText="模型已就绪；录音只进内存，本机识别。"
                    busyId={voiceBusyId}
                    onUse={(providerId) => void useVoiceProvider(providerId)}
                    onApprove={(extensionId) => void approveVoice(extensionId)}
                  />
                </div>
              </>
            )}
          </div>

          {voice && (voiceError || voice.lastError) && (
            <div className="text-[11px] leading-relaxed text-danger">
              {voiceError ? voiceError : `上次识别失败：${voice.lastError}`}
            </div>
          )}
        </div>
      </MediaCard>

      {/* 2026-12-15 用户要求：文字识别整块挪到这里，通用设置不再有开关。
          本机识别包可用时自动优先本机，否则用云端视觉模型；也可以点「使用这个」显式切换。 */}
      <MediaCard
        title="文字识别/视觉模型"
        hint="本机识别包和云端视觉模型；配了哪个就用哪个。"
      >
        <div className="space-y-2.5">
          <MediaRow
            role="ocr"
            info={state.ocr}
            endpoints={mediaEndpoints}
            busy={busy}
            emptyLabel="未设置"
            clearLabel="改回不用云端视觉模型"
            allowManual
            onPick={(endpointId, model, verified) =>
              void run(async () => {
                setOcrTestResult(null);
                setOcrTestError(null);
                const next = await api.setMediaModel(
                  "ocr",
                  endpointId,
                  model,
                  verified,
                );
                onOcrChanged();
                return next;
              })
            }
            onClear={() =>
              void run(async () => {
                setOcrTestResult(null);
                setOcrTestError(null);
                const next = await api.setMediaModel("ocr", null, null);
                onOcrChanged();
                return next;
              })
            }
          />

          <div className="rounded border border-line/60 bg-canvas/40 p-2.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-[11px] text-muted">文字识别提供方</span>
              {ocr && (
                <div className="flex shrink-0 items-center gap-1">
                  <button
                    type="button"
                    onClick={() => void testOcrImage()}
                    disabled={!ocr.available || ocrTesting}
                    data-tip={
                      !ocr.available
                        ? "先配置本机识别包或云端视觉模型"
                        : ocrActive?.kind === "cloud"
                          ? "选一张图片试识别；云端提供方会把这张图发到接入点"
                          : "选一张图片试识别（本机，不发给模型）"
                    }
                    className="cursor-pointer rounded px-1.5 py-0.5 text-[11px] text-muted hover:bg-hover hover:text-ink disabled:cursor-default disabled:opacity-50"
                  >
                    {ocrTesting ? "识别中…" : "测试识别"}
                  </button>
                  <button
                    type="button"
                    onClick={() => void refreshOcrPlugins()}
                    disabled={ocrRefreshing}
                    data-tip="重新扫描识别插件"
                    className="flex shrink-0 cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-muted hover:bg-hover hover:text-ink disabled:cursor-default disabled:opacity-60"
                  >
                    <RefreshIcon className="h-3 w-3" />
                    {ocrRefreshing ? "刷新中…" : "刷新插件"}
                  </button>
                </div>
              )}
            </div>

            {!ocr ? (
              <div className="mt-1.5 text-[11px] text-muted">
                正在读取识别状态…
              </div>
            ) : (
              <>
                {ocrTestError && (
                  <div className="mt-1.5 flex items-start justify-between gap-2 text-[11px] leading-relaxed text-danger">
                    <span className="selectable whitespace-pre-wrap break-words">
                      {ocrTestError}
                    </span>
                    <ResultCloseButton
                      onClose={() => {
                        setOcrTestResult(null);
                        setOcrTestError(null);
                      }}
                    />
                  </div>
                )}

                {ocrTestResult && (
                  <div className="mt-1.5 rounded-md border border-line/50 bg-base/30 px-2 py-1.5">
                    <div className="flex items-start justify-between gap-2">
                      <div className="flex flex-1 flex-wrap items-center gap-x-2 gap-y-0.5 text-[11px] text-muted">
                        <span
                          className="max-w-[16rem] truncate text-ink"
                          title={ocrTestResult.name}
                        >
                          {ocrTestResult.name}
                        </span>
                        <span>
                          {ocrTestResult.width}×{ocrTestResult.height}
                        </span>
                        <span>
                          用时{" "}
                          {ocrTestResult.elapsedMs >= 1000
                            ? `${(ocrTestResult.elapsedMs / 1000).toFixed(1)} 秒`
                            : `${ocrTestResult.elapsedMs} 毫秒`}
                        </span>
                        <span>{ocrTestResult.totalChars} 字</span>
                        {ocrTestResult.truncated && <span>只显示前 5 万字</span>}
                      </div>
                      <ResultCloseButton
                        onClose={() => {
                          setOcrTestResult(null);
                          setOcrTestError(null);
                        }}
                      />
                    </div>
                    <div className="mt-1 max-h-48 selectable overflow-auto whitespace-pre-wrap break-words rounded bg-panel/40 px-2 py-1.5 text-[12px] leading-relaxed text-ink">
                      {ocrTestResult.text ||
                        "没有识别到文字。它可能是纯图形、照片，或者文字太模糊。"}
                    </div>
                  </div>
                )}

                {ocrCloud ? (
                  <div className="mt-1.5 flex items-start justify-between gap-3">
                    <div className="min-w-0">
                      <div className="flex items-center gap-2 text-[12px] text-ink">
                        <span className="truncate">{ocrCloud.name}</span>
                        <span className="shrink-0 rounded bg-hover px-1.5 py-0.5 text-[10px] text-muted">
                          {ocrCloud.available ? "可用" : "不可用"}
                        </span>
                        {ocrCloud.active && (
                          <span className="shrink-0 rounded bg-accent-soft px-1.5 py-0.5 text-[10px] font-medium text-accent">
                            使用中
                          </span>
                        )}
                      </div>
                      <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
                        {ocrCloud.available
                          ? (ocrCloud.detail ?? "已配置云端视觉模型")
                          : ocrCloud.reason}
                      </div>
                    </div>
                    {ocrCloud.available && !ocrCloud.active && (
                      <button
                        type="button"
                        onClick={() => void useOcrProvider(ocrCloud.id)}
                        disabled={ocrBusyId !== null}
                        className="shrink-0 cursor-pointer rounded-md border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-default disabled:opacity-60"
                      >
                        {ocrBusyId === ocrCloud.id ? "切换中…" : "使用这个"}
                      </button>
                    )}
                  </div>
                ) : null}
                <div className="mt-2 border-t border-line/40 pt-2">
                  <LocalProviderBlock
                    providers={ocrLocal}
                    emptyText="还没有本地文字识别插件。到「扩展」安装并开启后，这里会出现。"
                    readyText="模型已就绪；识别在本机完成，图片不出网。"
                    busyId={ocrBusyId}
                    onUse={(providerId) => void useOcrProvider(providerId)}
                    onApprove={(extensionId) => void approveOcr(extensionId)}
                  />
                </div>
              </>
            )}
          </div>

          {ocr && ocrError && (
            <div className="text-[11px] leading-relaxed text-danger">
              {ocrError}
            </div>
          )}
        </div>
      </MediaCard>

      {error && (
        <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
          {error}
        </div>
      )}
    </div>
  );
}

/** 本地插件提供方共有的字段；语音输入和文字识别都能按这套结构渲染。 */
type LocalProviderStatus = {
  id: string;
  name: string;
  available: boolean;
  reason: string;
  active: boolean;
  extensionId: string | null;
};

/**
 * 本地插件列表：配音、语音输入和文字识别三块共用。
 *
 * 插件来自扩展系统，这里只展示状态、允许切换和授权开启；安装入口在「扩展」面板。
 * 配音提供方可以同时使用，不传 `onUse` 就不渲染「使用这个」按钮。
 */
function LocalProviderBlock({
  providers,
  emptyText,
  readyText,
  busyId,
  onUse,
  onApprove,
}: {
  providers: LocalProviderStatus[];
  emptyText: string;
  readyText: string;
  busyId: string | null;
  onUse?: (providerId: string) => void;
  onApprove: (extensionId: string) => void;
}) {
  return (
    <div>
      {providers.length === 0 ? (
        <div className="text-[11px] leading-relaxed text-muted">
          {emptyText}
        </div>
      ) : (
        <div className="divide-y divide-line/40">
          {providers.map((provider) => {
            const fixable =
              !provider.available &&
              provider.extensionId != null &&
              (provider.reason.includes("未开启") ||
                provider.reason.includes("授权"));
            return (
              <div
                key={provider.id}
                className="flex items-start justify-between gap-3 py-1.5 first:pt-0 last:pb-0"
              >
                <div className="min-w-0">
                  <div className="flex items-center gap-2 text-[12px] text-ink">
                    <span className="truncate">{provider.name}</span>
                    {provider.active && (
                      <span className="shrink-0 rounded bg-accent-soft px-1.5 py-0.5 text-[10px] font-medium text-accent">
                        使用中
                      </span>
                    )}
                  </div>
                  <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
                    {provider.available ? readyText : provider.reason}
                  </div>
                </div>
                <div className="flex shrink-0 items-center gap-2">
                  {onUse && provider.available && !provider.active && (
                    <button
                      type="button"
                      onClick={() => onUse(provider.id)}
                      disabled={busyId !== null}
                      className="cursor-pointer rounded-md border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-default disabled:opacity-60"
                    >
                      {busyId === provider.id ? "切换中…" : "使用这个"}
                    </button>
                  )}
                  {fixable && provider.extensionId && (
                    <button
                      type="button"
                      onClick={() => onApprove(provider.extensionId!)}
                      disabled={busyId !== null}
                      className="cursor-pointer rounded-md border border-accent/50 bg-accent-soft px-2.5 py-1 text-[12px] text-accent hover:border-accent disabled:cursor-default disabled:opacity-60"
                    >
                      {busyId === provider.extensionId ? "开启中…" : "授权并开启"}
                    </button>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}

/**
 * 一张模型卡片。图像、视频、配音、语音识别、文字识别五个用途共用这一套外观。
 *
 * 和「接入点」一样默认收起：标题行整行可点，提示小字跟在标题后面；
 * 展开后才渲染内容，收起时不会留下藏在下面的表单或按钮。
 *
 * `autoOpen` 给从通用设置「配置」跳过来的场景用：挂载时展开并滚到视野里。
 */
function MediaCard({
  title,
  hint,
  badge,
  autoOpen = false,
  children,
}: {
  title: string;
  hint: string;
  badge?: ReactNode;
  autoOpen?: boolean;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(autoOpen);
  const rootRef = useRef<HTMLElement | null>(null);
  useEffect(() => {
    if (!autoOpen) return;
    setOpen(true);
    const frame = requestAnimationFrame(() => {
      rootRef.current?.scrollIntoView({ block: "start" });
    });
    return () => cancelAnimationFrame(frame);
  }, [autoOpen]);

  // 展开后卡片会变高，靠底部的卡片容易长出视线；等布局落定再把整张卡片滚进来。
  function toggle() {
    const next = !open;
    setOpen(next);
    if (next) {
      requestAnimationFrame(() => {
        rootRef.current?.scrollIntoView({ block: "nearest", behavior: "smooth" });
      });
    }
  }

  return (
    <section
      ref={rootRef}
      className="rounded-lg border border-line/60 bg-panel/60 p-3.5"
    >
      <button
        onClick={toggle}
        className="flex w-full cursor-pointer items-center gap-1.5 text-left"
        aria-expanded={open}
        data-tip={open ? "收起" : "展开"}
      >
        <ChevronDown
          className={`h-3.5 w-3.5 shrink-0 text-muted transition-transform ${
            open ? "" : "-rotate-90"
          }`}
        />
        <span className="shrink-0 text-[13px] font-medium">{title}</span>
        {badge && <span className="shrink-0">{badge}</span>}
        <span className="truncate text-[11px] text-muted">{hint}</span>
      </button>
      {open && <div className="mt-2.5">{children}</div>}
    </section>
  );
}

/** 测试结果旁边的小 ×：清掉这次测试的结果和错误提示。 */
function ResultCloseButton({ onClose }: { onClose: () => void }) {
  return (
    <button
      type="button"
      onClick={onClose}
      aria-label="关闭测试结果"
      data-tip="关闭测试结果"
      className="shrink-0 cursor-pointer rounded p-0.5 text-muted hover:bg-hover hover:text-ink"
    >
      <XIcon className="h-3 w-3" />
    </button>
  );
}

function MediaRow({
  role,
  info,
  endpoints,
  busy,
  emptyLabel,
  clearLabel,
  allowManual,
  allowShowAll = true,
  onPick,
  onClear,
}: {
  role: MediaRole;
  info: MediaState["image"];
  endpoints: Endpoint[];
  busy: boolean;
  emptyLabel?: string;
  clearLabel?: string;
  /** 语音识别/配音：允许手动填列表里没有的模型名。 */
  allowManual?: boolean;
  /** 语音识别/配音：不提供「显示全部」，避免把别的类型的模型选进来。 */
  allowShowAll?: boolean;
  onPick: (endpointId: string, model: string, verified?: boolean) => void;
  onClear: () => void;
}) {
  const fallbackEmpty =
    role === "image"
      ? "未设置（不生成图片）"
      : role === "video"
        ? "未设置（不生成视频）"
        : role === "speech"
          ? "未设置（不生成配音）"
          : role === "ocr"
            ? "未设置（不用云端文字识别）"
            : "未设置（没有云端语音）";
  const fallbackClear =
    role === "audio"
      ? "改回不用云端语音"
      : role === "speech"
        ? "改回不生成配音"
        : role === "ocr"
          ? "改回不用云端文字识别"
          : "改回默认（用对话模型）";
  /** 云端文字识别要的是支持看图的对话模型；分类器把它们放在 text/unknown。 */
  const modelKinds: ModelKind[] =
    role === "ocr" ? ["text", "unknown"] : [role];

  return (
    <div className="flex items-center gap-2">
      <ModelPicker
        endpoints={endpoints}
        activeEndpointId={info?.endpointId ?? null}
        activeModel={info?.model ?? null}
        emptyLabel={emptyLabel ?? fallbackEmpty}
        kinds={modelKinds}
        allowManual={allowManual}
        allowShowAll={allowShowAll}
        disabled={busy || endpoints.length === 0}
        onPick={onPick}
      />
      {info && (
        <button
          onClick={onClear}
          disabled={busy}
          className="shrink-0 cursor-pointer text-[12px] text-muted hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
        >
          {clearLabel ?? fallbackClear}
        </button>
      )}
    </div>
  );
}

type SpeechDraftRow = {
  key: string;
  id: string | null;
  provider: string;
  label: string;
  voice: string;
};

/**
 * 把服务端「其他」条目合进本地草稿行：已有 id 的行保留用户正在编辑的内容，
 * 只在条目被删掉时移除；还没 id 的新行按 (提供方, 角色名, 音色) 认领刚保存出来的
 * id，保持同一个 key 不丢焦点；最后补上本地没有的条目。
 */
function reconcileSpeechRows(
  prev: SpeechDraftRow[],
  saved: SpeechState["saved"],
): SpeechDraftRow[] {
  const savedById = new Map(saved.map((e) => [e.id, e]));
  const used = new Set<string>();
  const next: SpeechDraftRow[] = [];
  for (const row of prev) {
    if (row.id !== null) {
      const entry = savedById.get(row.id);
      if (!entry) continue;
      used.add(entry.id);
      next.push(row);
    } else {
      const label = row.label.trim();
      const voice = row.voice.trim();
      const match =
        label && voice
          ? saved.find(
              (e) =>
                !used.has(e.id) &&
                e.provider === row.provider &&
                e.label === label &&
                e.voice === voice,
            )
          : undefined;
      if (match) {
        used.add(match.id);
        next.push({ ...row, id: match.id });
      } else {
        next.push(row);
      }
    }
  }
  for (const entry of saved) {
    if (used.has(entry.id)) continue;
    next.push({
      key: entry.id,
      id: entry.id,
      provider: entry.provider,
      label: entry.label,
      voice: entry.voice,
    });
  }
  return next;
}

/**
 * 配音的当前音色与「其他」角色音色。
 *
 * 当前音色可以跟当前提供方走（`Auto`，云端可手填 voice 参数），也可以固定到
 * 「其他」里的某条角色音色（`Saved`，以条目里的提供方为准，不被当前提供方
 * 覆盖）。「其他」按提供方分组，每组 1:N 维护「角色名 → 音色」。
 */
function SpeechVoiceEditor({
  speech,
  busy,
  onSetCurrent,
  onPickBuiltin,
  onSaveVoice,
  onRemoveVoice,
  onCloneVoice,
  onRenameClonedVoice,
  onDeleteClonedVoice,
  previewButton,
  previewResult,
}: {
  speech: SpeechState;
  busy: boolean;
  onSetCurrent: (current: CurrentVoice) => void;
  onPickBuiltin: (providerId: string, voice: string) => void;
  onSaveVoice: (
    id: string | null,
    provider: string,
    label: string,
    voice: string,
  ) => Promise<void>;
  onRemoveVoice: (id: string) => void;
  /** 返回 `null` 表示成功，否则是给用户看的错误。 */
  onCloneVoice: (
    provider: string,
    label: string,
    path: string,
  ) => Promise<string | null>;
  onRenameClonedVoice: (
    provider: string,
    voice: string,
    label: string,
  ) => Promise<string | null>;
  onDeleteClonedVoice: (provider: string, voice: string) => Promise<string | null>;
  previewButton?: ReactNode;
  /** 试听结果：紧挨「当前提供方」那一行下面显示。 */
  previewResult?: ReactNode;
}) {
  const [othersOpen, setOthersOpen] = useState(false);
  /** 正在独立窗口里管理克隆音色的提供方 id（一次只开一个）。 */
  const [cloneFor, setCloneFor] = useState<string | null>(null);
  const [cloneLabel, setCloneLabel] = useState("");
  const [clonePath, setClonePath] = useState<string | null>(null);
  const [cloneError, setCloneError] = useState<string | null>(null);
  const [cloneRunning, setCloneRunning] = useState(false);
  /** 克隆音色改名草稿：key = `${provider}0000${voiceId}`。 */
  const [renameDrafts, setRenameDrafts] = useState<Record<string, string>>({});
  const [deletingCloned, setDeletingCloned] = useState<{
    provider: string;
    voice: string;
    label: string;
  } | null>(null);
  /** 「当前音色」自定义下拉是否展开，以及哪些提供方的音色清单被展开（默认全收起）。 */
  const [voiceMenuOpen, setVoiceMenuOpen] = useState(false);
  const [voiceExpanded, setVoiceExpanded] = useState<Set<string>>(new Set());
  const voiceBtnRef = useRef<HTMLButtonElement>(null);
  const voicePopRef = useRef<HTMLDivElement>(null);
  const [voiceMenuPos, setVoiceMenuPos] = useState<PickerPos | null>(null);
  const [rows, setRows] = useState<SpeechDraftRow[]>(() =>
    speech.saved.map((e) => ({
      key: e.id,
      id: e.id,
      provider: e.provider,
      label: e.label,
      voice: e.voice,
    })),
  );
  const rowsRef = useRef(rows);
  rowsRef.current = rows;
  const speechRef = useRef(speech);
  speechRef.current = speech;
  /** callback 里有在途的自动保存；值为 true 表示保存期间又改过，等回来再存一次。 */
  const pendingSaves = useRef(new Map<string, boolean>());
  const savedSnapshots = useRef(new Map<string, string>());
  const rowTimers = useRef(new Map<string, number>());
  /** 每条角色行下方的红字提示（保存失败时出现，改名字或保存成功后消失）。 */
  const [rowErrors, setRowErrors] = useState<Record<string, string>>({});
  /** 角色名输入框，重名时把焦点留在框里。 */
  const labelInputs = useRef(new Map<string, HTMLInputElement>());

  function setRowError(key: string, message: string | null) {
    setRowErrors((prev) => {
      if (message === null) {
        if (!(key in prev)) return prev;
        const next = { ...prev };
        delete next[key];
        return next;
      }
      return prev[key] === message ? prev : { ...prev, [key]: message };
    });
  }

  useEffect(() => {
    setRows((prev) => reconcileSpeechRows(prev, speech.saved));
  }, [speech.saved]);

  useEffect(
    () => () => {
      for (const id of rowTimers.current.values()) window.clearTimeout(id);
      rowTimers.current.clear();
      pendingSaves.current.clear();
    },
    [],
  );

  useEffect(() => {
    if (cloneFor === null) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      if (deletingCloned) {
        setDeletingCloned(null);
      } else if (!cloneRunning) {
        closeCloneDialog();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
    // closeCloneDialog 只改本地状态；按当前开关状态决定是否响应 Esc。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [cloneFor, deletingCloned, cloneRunning]);

  const updateVoiceMenuPos = useCallback(() => {
    const btn = voiceBtnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const margin = 8;
    const gap = 4;
    // 下拉浮层和触发框等宽，左右边缘对齐；窄屏时按可用宽度收缩。
    const width = Math.min(rect.width, window.innerWidth - margin * 2);
    const left = Math.min(
      Math.max(rect.left, margin),
      Math.max(margin, window.innerWidth - width - margin),
    );
    const below = window.innerHeight - rect.bottom - gap - margin;
    const above = rect.top - gap - margin;
    const flip = below < 180 && above > below;
    const next: PickerPos = flip
      ? { left, width, bottom: window.innerHeight - rect.top + gap }
      : { left, width, top: rect.bottom + gap };
    setVoiceMenuPos((prev) =>
      prev &&
      prev.left === next.left &&
      prev.width === next.width &&
      prev.top === next.top &&
      prev.bottom === next.bottom
        ? prev
        : next,
    );
  }, []);

  useLayoutEffect(() => {
    if (!voiceMenuOpen) {
      setVoiceMenuPos(null);
      return;
    }
    updateVoiceMenuPos();
    window.addEventListener("resize", updateVoiceMenuPos);
    window.addEventListener("scroll", updateVoiceMenuPos, true);
    return () => {
      window.removeEventListener("resize", updateVoiceMenuPos);
      window.removeEventListener("scroll", updateVoiceMenuPos, true);
    };
  }, [voiceMenuOpen, updateVoiceMenuPos]);

  useEffect(() => {
    if (!voiceMenuOpen) return;
    function onDown(e: MouseEvent) {
      const target = e.target as Node;
      if (
        !voiceBtnRef.current?.contains(target) &&
        !voicePopRef.current?.contains(target)
      ) {
        closeVoiceMenu();
      }
    }
    function onKey(e: KeyboardEvent) {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopImmediatePropagation();
      closeVoiceMenu();
    }
    document.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey, true);
    };
    // closeVoiceMenu 只改本地状态；按当前开关决定是否响应。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [voiceMenuOpen]);

  const autoVoice =
    speech.current.kind === "auto" ? (speech.current.voice ?? "") : "";
  const resolved = speech.resolved;

  let selectValue = "";
  if (speech.current.kind === "saved") {
    selectValue = `saved:${speech.current.entryId}`;
  } else if (autoVoice.trim() !== "") {
    const ordered = [...speech.providers].sort(
      (x, y) => Number(y.active) - Number(x.active),
    );
    const match = ordered
      .flatMap((p) => p.voices.map((v) => ({ p, v })))
      .find(({ v }) => v.id === autoVoice);
    selectValue = match ? `voice:${match.p.id}:${match.v.id}` : "custom";
  } else if (resolved.ok && resolved.providerId && resolved.voice) {
    const match = speech.providers
      .find((p) => p.id === resolved.providerId)
      ?.voices.find((v) => v.id === resolved.voice);
    if (match) selectValue = `voice:${resolved.providerId}:${match.id}`;
  }

  const providerIds = new Set(speech.providers.map((p) => p.id));
  // 所属插件还没添加或已被移除的角色（插件添加了但没开启的仍在 providers 里，不算）。
  const orphanSaved = speech.saved.filter((e) => !providerIds.has(e.provider));
  const current = speech.current;
  const missingEntryId = current.kind === "saved" ? current.entryId : "";
  const selectedSavedMissing =
    current.kind === "saved" &&
    !speech.saved.some((e) => e.id === current.entryId);

  const voiceSelectLabel = (() => {
    if (selectValue === "custom") return `自定义音色：${autoVoice}`;
    if (selectValue.startsWith("saved:")) {
      const id = selectValue.slice("saved:".length);
      const e = speech.saved.find((x) => x.id === id);
      if (!e) return `已失效的角色条目（${id}）`;
      return providerIds.has(e.provider)
        ? `角色「${e.label}」 · ${e.voice}${e.available ? "" : "（不可用）"}`
        : `角色「${e.label}」 · ${e.providerName} · ${e.voice}（不可用）`;
    }
    if (selectValue.startsWith("voice:")) {
      const rest = selectValue.slice("voice:".length);
      const sep = rest.indexOf(":");
      if (sep > 0) {
        const pid = rest.slice(0, sep);
        const vid = rest.slice(sep + 1);
        const v = speech.providers
          .find((p) => p.id === pid)
          ?.voices.find((x) => x.id === vid);
        if (v) {
          return `${v.label}（${v.id}${v.default ? "，默认" : ""}${v.cloned ? "，克隆" : ""}）`;
        }
      }
    }
    return "请选择配音角色或本地音色";
  })();

  function closeVoiceMenu() {
    setVoiceMenuOpen(false);
    setVoiceExpanded(new Set());
  }

  function voiceMenuItems(): ReactNode[] {
    const items: ReactNode[] = [];
    const pick = (value: string) => {
      if (value.startsWith("saved:")) {
        onSetCurrent({ kind: "saved", entryId: value.slice("saved:".length) });
      } else if (value.startsWith("voice:")) {
        const rest = value.slice("voice:".length);
        const sep = rest.indexOf(":");
        if (sep > 0) {
          onPickBuiltin(rest.slice(0, sep), rest.slice(sep + 1));
        }
      }
      closeVoiceMenu();
    };
    const list = speech.providers.filter((p) => {
      // 本地插件没开启（或不可用）时不在当前配音下拉框里展示它的角色和音色；
      // 「其他」列表和提供方列表仍照常展示它的卡片和原因。
      if (p.kind === "localPlugin" && !p.available) return false;
      const entries = speech.saved.filter((e) => e.provider === p.id);
      return p.voices.length > 0 || entries.length > 0;
    });
    list.forEach((p, idx) => {
      const entries = speech.saved.filter((e) => e.provider === p.id);
      if (idx > 0) items.push(<PopMenuDivider key={`div-${p.id}`} />);
      items.push(<PopMenuLabel key={`label-${p.id}`}>{p.name}</PopMenuLabel>);
      entries.forEach((e) => {
        const value = `saved:${e.id}`;
        items.push(
          <PopMenuItem
            key={value}
            checked={selectValue === value}
            onClick={() => pick(value)}
          >
            {`角色「${e.label}」 · ${e.voice}${e.available ? "" : "（不可用）"}`}
          </PopMenuItem>,
        );
      });
      if (p.voices.length > 0) {
        const expanded = voiceExpanded.has(p.id);
        items.push(
          <button
            key={`fold-${p.id}`}
            type="button"
            aria-expanded={expanded}
            onClick={() =>
              setVoiceExpanded((prev) => {
                const next = new Set(prev);
                if (next.has(p.id)) next.delete(p.id);
                else next.add(p.id);
                return next;
              })
            }
            className="flex w-full cursor-pointer items-center gap-1.5 px-2.5 py-1.5 text-left text-[12px] text-muted hover:bg-hover hover:text-ink"
          >
            {expanded ? (
              <ChevronDown className="h-3 w-3 shrink-0" />
            ) : (
              <ChevronRight className="h-3 w-3 shrink-0" />
            )}
            音色
            <span className="text-[11px]">（{p.voices.length}）</span>
          </button>,
        );
        if (expanded) {
          p.voices.forEach((v) => {
            const value = `voice:${p.id}:${v.id}`;
            items.push(
              <PopMenuItem
                key={value}
                checked={selectValue === value}
                onClick={() => pick(value)}
              >
                <span className="pl-3">
                  {`${v.label}（${v.id}${v.default ? "，默认" : ""}${v.cloned ? "，克隆" : ""}）`}
                </span>
              </PopMenuItem>,
            );
          });
        }
      }
    });
    if (selectedSavedMissing) {
      const value = `saved:${missingEntryId}`;
      if (items.length > 0) items.push(<PopMenuDivider key="div-missing" />);
      items.push(
        <PopMenuItem
          key={value}
          checked={selectValue === value}
          onClick={() => pick(value)}
        >
          {`已失效的角色条目（${missingEntryId}）`}
        </PopMenuItem>,
      );
    }
    if (selectValue === "custom") {
      if (items.length > 0) items.push(<PopMenuDivider key="div-custom" />);
      items.push(
        <PopMenuItem key="custom" checked onClick={closeVoiceMenu}>
          {`自定义音色：${autoVoice}`}
        </PopMenuItem>,
      );
    }
    return items;
  }

  type ProviderGroup = {
    id: string;
    name: string;
    kind: string;
    available: boolean;
    reason: string;
    voices: SpeechState["providers"][number]["voices"];
    /** 插件清单声明了 `tts.voiceClone: true`。 */
    voiceClone: boolean;
  };
  const groups: ProviderGroup[] = speech.providers.map((p) => ({
    id: p.id,
    name: p.name,
    kind: p.kind,
    available: p.available,
    reason: p.reason,
    voices: p.voices,
    voiceClone: p.voiceClone,
  }));
  function cloneKey(provider: string, voiceId: string) {
    return JSON.stringify([provider, voiceId]);
  }

  const cloneGroup =
    cloneFor === null ? null : (groups.find((g) => g.id === cloneFor) ?? null);
  const clonedVoices = cloneGroup
    ? cloneGroup.voices.filter((v) => v.cloned)
    : [];

  function openCloneDialog(providerId: string) {
    setCloneFor(providerId);
    setCloneLabel("");
    setClonePath(null);
    setCloneError(null);
    setDeletingCloned(null);
  }

  function closeCloneDialog() {
    setCloneFor(null);
    setCloneLabel("");
    setClonePath(null);
    setCloneError(null);
    setDeletingCloned(null);
  }

  async function pickCloneAudio() {
    setCloneError(null);
    try {
      const picked = await open({
        multiple: false,
        title: "选择参考音频（WAV）",
        filters: [{ name: "WAV 参考音频", extensions: ["wav"] }],
      });
      const path = typeof picked === "string" ? picked : (picked?.[0] ?? null);
      if (!path) return;
      setClonePath(path);
      setCloneLabel((prev) => (prev.trim() !== "" ? prev : fileNameNoExt(path)));
    } catch (e) {
      setCloneError(errText(e));
    }
  }

  async function submitClone(providerId: string) {
    const label = cloneLabel.trim();
    if (!label || !clonePath) return;
    setCloneRunning(true);
    setCloneError(null);
    const err = await onCloneVoice(providerId, label, clonePath);
    setCloneRunning(false);
    if (err) {
      setCloneError(err);
      return;
    }
    closeCloneDialog();
  }

  async function commitRenameCloned(
    providerId: string,
    voiceId: string,
    currentLabel: string,
  ) {
    const key = cloneKey(providerId, voiceId);
    const draft = renameDrafts[key];
    if (draft === undefined) return;
    const label = draft.trim();
    if (label === "" || label === currentLabel) {
      setRenameDrafts((prev) => {
        const next = { ...prev };
        delete next[key];
        return next;
      });
      return;
    }
    const err = await onRenameClonedVoice(providerId, voiceId, label);
    if (err === null) {
      setRenameDrafts((prev) => {
        const next = { ...prev };
        delete next[key];
        return next;
      });
    }
  }

  function addRow(group: ProviderGroup) {
    setRows((prev) => {
      let defaultVoice: string;
      if (group.kind === "localPlugin") {
        // 本地音色已经被别的角色占用的就不再给新角色当默认值；都占满了就先空着。
        const used = new Set(
          prev
            .filter((r) => r.provider === group.id)
            .map((r) => r.voice.trim())
            .filter((v) => v !== ""),
        );
        const available = group.voices.filter((v) => !used.has(v.id));
        defaultVoice =
          available.find((v) => v.default)?.id ?? available[0]?.id ?? "";
      } else {
        defaultVoice =
          group.voices.find((v) => v.default)?.id ?? group.voices[0]?.id ?? "";
      }
      return [
        ...prev,
        {
          key: `new-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
          id: null,
          provider: group.id,
          label: "",
          voice: defaultVoice,
        },
      ];
    });
  }

  function updateRow(key: string, patch: Partial<SpeechDraftRow>) {
    setRows((prev) =>
      prev.map((r) => (r.key === key ? { ...r, ...patch } : r)),
    );
  }

  function rowSnapshot(row: SpeechDraftRow) {
    return `${row.provider}\u0000${row.label.trim()}\u0000${row.voice.trim()}`;
  }

  /** 行内改了角色名/音色就自动存：去掉行内「添加/保存」按钮，靠防抖 + 失焦提交。 */
  function saveRowIfReady(key: string) {
    const row = rowsRef.current.find((r) => r.key === key);
    if (!row) return;
    const label = row.label.trim();
    const voice = row.voice.trim();
    if (!label || !voice) return;
    const snap = rowSnapshot(row);
    if (savedSnapshots.current.get(key) === snap) return;
    const saved = speechRef.current.saved;
    if (row.id !== null) {
      const existing = saved.find((e) => e.id === row.id);
      if (
        existing &&
        existing.provider === row.provider &&
        existing.label === label &&
        existing.voice === voice
      ) {
        savedSnapshots.current.set(key, snap);
        return;
      }
    } else if (
      saved.some(
        (e) =>
          e.provider === row.provider &&
          e.label === label &&
          e.voice === voice,
      )
    ) {
      // 已经存进去了，等 reconcileSpeechRows 把 id 认领回来，避免重复新建。
      return;
    }
    if (pendingSaves.current.has(key)) {
      pendingSaves.current.set(key, true);
      return;
    }
    pendingSaves.current.set(key, false);
    void onSaveVoice(row.id, row.provider, label, voice)
      .then(() => {
        setRowError(key, null);
        const dirty = pendingSaves.current.get(key) === true;
        pendingSaves.current.delete(key);
        savedSnapshots.current.set(key, snap);
        if (dirty) scheduleRowSave(key, 300);
      })
      .catch((e) => {
        const msg = errText(e);
        setRowError(key, msg);
        if (msg.startsWith("已经存在「")) {
          // 角色名重复：焦点留在角色框里，方便直接改名字。
          window.setTimeout(() => labelInputs.current.get(key)?.focus(), 0);
        }
        const dirty = pendingSaves.current.get(key) === true;
        pendingSaves.current.delete(key);
        savedSnapshots.current.delete(key);
        if (dirty) scheduleRowSave(key, 300);
      });
  }

  function scheduleRowSave(key: string, delay = 600) {
    const timers = rowTimers.current;
    const prev = timers.get(key);
    if (prev !== undefined) window.clearTimeout(prev);
    timers.set(
      key,
      window.setTimeout(() => {
        timers.delete(key);
        saveRowIfReady(key);
      }, delay),
    );
  }

  function flushRow(key: string) {
    const timers = rowTimers.current;
    const prev = timers.get(key);
    if (prev !== undefined) {
      window.clearTimeout(prev);
      timers.delete(key);
    }
    saveRowIfReady(key);
  }

  function removeRow(row: SpeechDraftRow) {
    const timers = rowTimers.current;
    const prev = timers.get(row.key);
    if (prev !== undefined) {
      window.clearTimeout(prev);
      timers.delete(row.key);
    }
    savedSnapshots.current.delete(row.key);
    setRowError(row.key, null);
    if (row.id === null) {
      setRows((prevRows) => prevRows.filter((r) => r.key !== row.key));
      return;
    }
    onRemoveVoice(row.id);
  }

  return (
    <div className="mt-2.5 rounded border border-line/60 bg-canvas/40 p-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <span className="shrink-0 text-[11px] text-muted">当前配音</span>
        <div className="relative w-[280px] max-w-full min-w-0">
          <button
            ref={voiceBtnRef}
            type="button"
            onClick={() => {
              if (voiceMenuOpen) {
                closeVoiceMenu();
              } else {
                setVoiceExpanded(new Set());
                setVoiceMenuOpen(true);
              }
            }}
            disabled={busy}
            className="flex w-full min-w-0 cursor-pointer items-center gap-1.5 rounded border border-line bg-canvas px-2 py-1 text-[12px] hover:border-accent disabled:cursor-not-allowed disabled:opacity-50"
          >
            <span className="min-w-0 flex-1 truncate">{voiceSelectLabel}</span>
            <ChevronDown className="h-3 w-3 shrink-0 text-muted" />
          </button>
          {voiceMenuOpen &&
            voiceMenuPos &&
            createPortal(
              <div
                ref={voicePopRef}
                className="fixed z-50 overflow-y-auto rounded-lg"
                style={{
                  left: voiceMenuPos.left,
                  top: voiceMenuPos.top,
                  bottom: voiceMenuPos.bottom,
                  width: voiceMenuPos.width,
                  // 上方弹出时限制在按钮上沿之上，避免盖住触发框。
                  maxHeight:
                    voiceMenuPos.top !== undefined
                      ? Math.max(
                          120,
                          window.innerHeight - voiceMenuPos.top - 8,
                        )
                      : Math.max(
                          120,
                          window.innerHeight - (voiceMenuPos.bottom ?? 0) - 8,
                        ),
                }}
              >
                <PopMenu label="当前配音">
                  {voiceMenuItems()}
                </PopMenu>
              </div>,
              document.body,
            )}
        </div>
        <button
          onClick={() => setOthersOpen((open) => !open)}
          aria-expanded={othersOpen}
          className={`shrink-0 cursor-pointer rounded border px-2 py-1 text-[11px] ${
            othersOpen
              ? "border-accent text-accent"
              : "border-line text-muted hover:border-accent hover:text-accent"
          }`}
        >
          其他
        </button>
      </div>

      <div className="mt-1.5 flex flex-wrap items-center gap-1.5 text-[11px] leading-relaxed">
        {resolved.ok ? (
          <span className="text-muted">
            配音提供方：
            <span className="text-ink">
              {resolved.providerName}
              {resolved.target && resolved.target !== resolved.providerName
                ? `（${resolved.target}）`
                : ""}
            </span>
          </span>
        ) : (
          <span className="text-danger">{resolved.error}</span>
        )}
        {previewButton}
      </div>
      {previewResult}
      {resolved.warnings.map((w, i) => (
        <div key={i} className="mt-0.5 text-[11px] leading-relaxed text-muted">
          ⚠ {w}
        </div>
      ))}

      {othersOpen && (
        <>
          <div className="mt-2 border-t border-line/50 pt-2">
            <div className="space-y-2">
              {groups.map((group) => {
                const groupRows = rows.filter((r) => r.provider === group.id);
                return (
                  <div
                    key={group.id}
                    className="rounded border border-line/50 bg-canvas/30 p-2"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex min-w-0 items-center gap-2">
                        <span className="truncate text-[12px] text-ink">
                          {group.name}
                        </span>
                        <span className="shrink-0 rounded bg-hover px-1.5 py-0.5 text-[10px] text-muted">
                          {group.available ? "可用" : "不可用"}
                        </span>
                      </div>
                      <div className="flex shrink-0 items-center gap-1.5">
                        {group.voiceClone && (
                          <button
                            type="button"
                            onClick={() => openCloneDialog(group.id)}
                            disabled={busy || !group.available}
                            className="shrink-0 cursor-pointer rounded border border-line px-2 py-0.5 text-[11px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                          >
                            克隆音色
                          </button>
                        )}
                        <button
                          type="button"
                          onClick={() => addRow(group)}
                          disabled={busy || !group.available}
                          className="shrink-0 cursor-pointer rounded border border-line px-2 py-0.5 text-[11px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                        >
                          添加角色
                        </button>
                      </div>
                    </div>
                    {!group.available && (
                      <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
                        {group.reason}
                      </div>
                    )}
                    <div className="mt-1.5 space-y-1.5">
                      {groupRows.length === 0 ? (
                        <div className="text-[11px] text-muted">
                          还没有保存角色音色。
                        </div>
                      ) : (
                        groupRows.map((row) => {
                          const editable = group.available && !busy;
                          const flushOnEnter = (
                            e: React.KeyboardEvent<HTMLElement>,
                          ) => {
                            if (e.key === "Enter") {
                              e.preventDefault();
                              flushRow(row.key);
                            }
                          };
                          return (
                            <div
                              key={row.key}
                              className="flex flex-wrap items-center gap-1.5"
                            >
                              <input
                                ref={(el) => {
                                  if (el) labelInputs.current.set(row.key, el);
                                  else labelInputs.current.delete(row.key);
                                }}
                                value={row.label}
                                onChange={(e) => {
                                  updateRow(row.key, { label: e.target.value });
                                  // 改了名字就先把重名提示收起来，保存时再重新判定。
                                  setRowError(row.key, null);
                                  scheduleRowSave(row.key);
                                }}
                                onBlur={() => flushRow(row.key)}
                                onKeyDown={flushOnEnter}
                                disabled={!editable}
                                placeholder="角色名，例如：旁白"
                                className="min-w-0 flex-1 rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/60 focus:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                              />
                              {group.kind === "localPlugin" ? (
                                <select
                                  value={row.voice}
                                  onChange={(e) => {
                                    updateRow(row.key, {
                                      voice: e.target.value,
                                    });
                                    scheduleRowSave(row.key);
                                  }}
                                  onBlur={() => flushRow(row.key)}
                                  disabled={!editable}
                                  className="min-w-0 flex-[1.3] cursor-pointer rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none hover:border-accent focus:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                                >
                                  {row.voice === "" && (
                                    <option value="">选择音色</option>
                                  )}
                                  {row.voice !== "" &&
                                    !group.voices.some(
                                      (v) => v.id === row.voice,
                                    ) && (
                                      <option value={row.voice}>
                                        {row.voice}（不在清单）
                                      </option>
                                    )}
                                  {group.voices
                                    .filter((v) => {
                                      if (v.id === row.voice) return true;
                                      if (group.kind !== "localPlugin") {
                                        return true;
                                      }
                                      return !rows.some(
                                        (r) =>
                                          r.provider === group.id &&
                                          r.key !== row.key &&
                                          r.voice.trim() === v.id,
                                      );
                                    })
                                    .map((v) => (
                                      <option key={v.id} value={v.id}>
                                        {`${v.label}（${v.id}${v.cloned ? "，克隆" : ""}）`}
                                      </option>
                                    ))}
                                </select>
                              ) : (
                                <input
                                  value={row.voice}
                                  onChange={(e) => {
                                    updateRow(row.key, {
                                      voice: e.target.value,
                                    });
                                    scheduleRowSave(row.key);
                                  }}
                                  onBlur={() => flushRow(row.key)}
                                  onKeyDown={flushOnEnter}
                                  disabled={!editable}
                                  placeholder="voice 参数，例如：Cherry"
                                  className="min-w-0 flex-[1.3] rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/60 focus:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                                />
                              )}
                              <button
                                type="button"
                                onClick={() => removeRow(row)}
                                disabled={busy}
                                className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-danger hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
                              >
                                移除
                              </button>
                              {rowErrors[row.key] && (
                                <div className="basis-full text-[11px] leading-relaxed text-danger">
                                  {rowErrors[row.key]}
                                </div>
                              )}
                            </div>
                          );
                        })
                      )}
                    </div>
                  </div>
                );
              })}
              {orphanSaved.length > 0 && (
                <div className="rounded border border-dashed border-line/70 bg-canvas/30 p-2">
                  <div className="flex items-center gap-2">
                    <span className="truncate text-[12px] text-ink">
                      失效角色
                    </span>
                    <span className="shrink-0 rounded bg-hover px-1.5 py-0.5 text-[10px] text-muted">
                      不可用
                    </span>
                  </div>
                  <div className="mt-0.5 text-[11px] leading-relaxed text-muted">
                    这些角色所属的插件还没添加或已经被移除，暂时不能用于配音。重新添加对应插件后会自动恢复；也可以直接移除。
                  </div>
                  <div className="mt-1.5 space-y-1.5">
                    {orphanSaved.map((e) => (
                      <div
                        key={e.id}
                        className="flex flex-wrap items-center gap-1.5 rounded border border-line/50 bg-canvas/40 px-2 py-1.5"
                      >
                        <div className="min-w-0 flex-1">
                          <div className="truncate text-[12px] text-ink">
                            {e.label}
                          </div>
                          <div className="truncate text-[11px] text-muted">
                            {`提供方：${e.providerName} · 音色：${e.voice}`}
                          </div>
                        </div>
                        <button
                          type="button"
                          onClick={() => onRemoveVoice(e.id)}
                          disabled={busy}
                          className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-danger hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
                        >
                          移除
                        </button>
                      </div>
                    ))}
                  </div>
                </div>
              )}
            </div>
          </div>
        </>
      )}
      {cloneGroup &&
        createPortal(
          <div
            className="dialog-backdrop fixed inset-0 z-[60] flex items-center justify-center p-8"
            onMouseDown={(e) => {
              if (e.target === e.currentTarget && !cloneRunning) {
                closeCloneDialog();
              }
            }}
          >
          <div className="dialog-card flex max-h-[520px] w-[520px] max-w-full flex-col rounded-xl border border-line bg-canvas p-4 shadow-2xl">
            <div className="flex shrink-0 items-center justify-between">
              <div className="min-w-0 truncate text-[13px] font-medium">
                克隆音色 · {cloneGroup.name}
              </div>
              <button
                onClick={() => {
                  if (!cloneRunning) closeCloneDialog();
                }}
                disabled={cloneRunning}
                className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover disabled:cursor-not-allowed disabled:opacity-50"
                aria-label="关闭"
              >
                <XIcon className="h-3.5 w-3.5" />
              </button>
            </div>
            <div className="mt-1 shrink-0 text-[11px] leading-relaxed text-muted">
              克隆音色保存在插件包的 voices/
              目录里；只要插件包还在，重新添加插件后克隆音色仍然保留。
            </div>

            <div className="mt-3 shrink-0 rounded border border-line/60 bg-panel/60 p-2.5">
              <div className="text-[11px] text-muted">添加克隆音色</div>
              <div className="mt-1.5 flex flex-wrap items-center gap-1.5">
                <input
                  value={cloneLabel}
                  onChange={(e) => setCloneLabel(e.target.value)}
                  maxLength={64}
                  disabled={cloneRunning || busy}
                  placeholder="音色名，例如：我的声音"
                  className="min-w-0 flex-1 rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/60 focus:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                />
                <button
                  type="button"
                  onClick={() => void pickCloneAudio()}
                  disabled={cloneRunning || busy}
                  className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                >
                  选择 WAV…
                </button>
              </div>
              <div
                className="mt-1 truncate text-[11px] text-muted"
                data-tip={clonePath ?? undefined}
              >
                {clonePath ? `已选：${fileName(clonePath)}` : "未选择参考音频"}
              </div>
              <div className="mt-1 text-[11px] leading-relaxed text-muted">
                参考音频要求：48 kHz、立体声、16-bit PCM WAV，不超过 64
                MiB。文件会复制到插件包的 voices/ 目录。
              </div>
              {cloneError && (
                <div className="selectable mt-1 whitespace-pre-wrap break-words text-[11px] text-danger">
                  {cloneError}
                </div>
              )}
              <div className="mt-1.5 flex items-center gap-1.5">
                <button
                  type="button"
                  onClick={() => void submitClone(cloneGroup.id)}
                  disabled={
                    cloneRunning ||
                    busy ||
                    cloneLabel.trim() === "" ||
                    !clonePath
                  }
                  className="cursor-pointer rounded bg-accent px-2.5 py-1 text-[11px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
                >
                  {cloneRunning ? "导入中…" : "导入克隆音色"}
                </button>
              </div>
            </div>

            <div className="mt-3 flex min-h-0 flex-1 flex-col">
              <div className="shrink-0 text-[11px] text-muted">
                已有克隆音色
              </div>
              {clonedVoices.length === 0 ? (
                <div className="mt-1 shrink-0 text-[11px] text-muted">
                  还没有克隆音色。在上方导入一段参考音频后会出现在这里。
                </div>
              ) : (
                <div className="mt-1.5 min-h-0 flex-1 space-y-1.5 overflow-y-auto pr-0.5">
                  {clonedVoices.map((v) => {
                    const key = cloneKey(cloneGroup.id, v.id);
                    const draft = renameDrafts[key] ?? v.label;
                    const editable =
                      cloneGroup.available && !busy && !cloneRunning;
                    return (
                      <div
                        key={v.id}
                        className="flex flex-wrap items-center gap-1.5"
                      >
                        <input
                          value={draft}
                          onChange={(e) =>
                            setRenameDrafts((prev) => ({
                              ...prev,
                              [key]: e.target.value,
                            }))
                          }
                          onBlur={() =>
                            void commitRenameCloned(
                              cloneGroup.id,
                              v.id,
                              v.label,
                            )
                          }
                          onKeyDown={(e) => {
                            if (e.key === "Enter") {
                              e.preventDefault();
                              e.currentTarget.blur();
                            }
                          }}
                          disabled={!editable}
                          maxLength={64}
                          placeholder="音色名"
                          className="min-w-0 flex-1 rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/60 focus:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                        />
                        <span className="shrink-0 text-[11px] text-muted">
                          {v.id} · 克隆
                        </span>
                        <button
                          type="button"
                          onClick={() =>
                            setDeletingCloned({
                              provider: cloneGroup.id,
                              voice: v.id,
                              label: v.label,
                            })
                          }
                          disabled={!editable || deletingCloned !== null}
                          className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-danger hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
                        >
                          删除
                        </button>
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          </div>

          {deletingCloned && (
            <ConfirmActionDialog
              title={`删除克隆音色「${deletingCloned.label}」？`}
              actionLabel="删除"
              busyLabel="删除中…"
              tone="danger"
              icon={<TrashIcon className="h-3.5 w-3.5" />}
              onCancel={() => setDeletingCloned(null)}
              onConfirm={async () => {
                const err = await onDeleteClonedVoice(
                  deletingCloned.provider,
                  deletingCloned.voice,
                );
                if (err !== null) throw new Error(err);
                setDeletingCloned(null);
              }}
            >
              <p>
                会从插件包的 voices/
                目录删掉这段参考音频，之后不能再选这个音色。当前音色或「其他」角色如果正在用它，会自动回退到默认音色或提示失效。
              </p>
              <p>内置音色不受影响；插件本身和其它克隆音色也不会被改动。</p>
            </ConfirmActionDialog>
          )}
          </div>,
          document.body,
        )}
    </div>
  );
}

function fileName(path: string): string {
  return path.split(/[\\/]/).pop() || path;
}

function fileNameNoExt(path: string): string {
  return fileName(path).replace(/\.[^.]+$/, "");
}

// ─────────────────────────── 联网 ───────────────────────────

const ROLE_LABEL: Record<WebRole, string> = { search: "搜索", fetch: "抓取" };

/**
 * 联网来源：搜索和抓取是**两个独立的槽位**。
 *
 * 有的服务商两样都做（DeepSeek），有的只做其中一样（内置 Bing 只搜索、
 * 内置直连只抓取）。两个槽位各自按 `capabilities` 过滤，不要求成对出现。
 * 搜索来源只负责给出网址；抓取来源永远有一个可用的内置直连兜底。
 *
 * 联网开关也在这里（2026-11-05 从输入框底下挪过来）：关着时后端一个网络请求都
 * 不发，搜索和抓取来源配了也用不上。开关是全局偏好，存在 localStorage，下一句
 * 消息就按新值走。
 */
function WebSettingsSection({
  endpoints,
  webOn,
  onToggleWeb,
}: {
  endpoints: Endpoint[];
  webOn: boolean;
  onToggleWeb: (on: boolean) => void;
}) {
  const [state, setState] = useState<WebState | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 「服务商」这一栏默认收起（和「接入点」一致）；点栏头可以展开。 */
  const [providersOpen, setProvidersOpen] = useState(false);
  /** 正在单独窗口里配置的服务商 id。 */
  const [configuringId, setConfiguringId] = useState<string | null>(null);

  useEffect(() => {
    void api
      .getWebState()
      .then(setState)
      .catch((e) => setError(errText(e)));
  }, []);

  async function run(fn: () => Promise<WebState>) {
    setBusy(true);
    setError(null);
    try {
      setState(await fn());
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  /** 重置某个服务商。返回是否成功，行内确认块据此决定要不要收起。 */
  async function resetProvider(id: string): Promise<boolean> {
    setBusy(true);
    setError(null);
    try {
      setState(await api.resetWebProviderConfig(id));
      return true;
    } catch (e) {
      setError(errText(e));
      return false;
    } finally {
      setBusy(false);
    }
  }

  const description =
    "搜索负责把问题变成候选网页，抓取负责读回网页正文；两者可以来自不同服务商。查看网页时只抓当前这一页，不会整站爬取。";

  // 开关不依赖后端状态：它存在 localStorage，下一句消息随 `webEnabled` 带给后端。
  // 所以即使联网来源没读到，这颗开关也得能切。
  const switchCard = (
    <section className="flex items-center gap-3 rounded-lg border border-line/60 bg-panel/60 p-3.5">
      <div className="min-w-0 flex-1">
        <div className="flex items-center gap-2">
          <span className="text-[13px]">联网开关</span>
          <span
            className={`rounded px-1.5 text-[11px] ${
              webOn ? "bg-accent-soft text-accent" : "bg-line/60 text-muted"
            }`}
          >
            {webOn ? "已开启" : "关着"}
          </span>
        </div>
        <div className="mt-1 text-[11px] leading-relaxed text-muted">
          {webOn ? (
            <>
              允许 AI 为了答好一句话去网上查资料。查不查由它判断，不是每句都查；
              关掉之后下一句起一个网络请求都不发。
            </>
          ) : (
            <>
              现在关着：不会发出任何联网请求，下面配好的搜索和抓取来源也不会被调用。
              打开后是<strong className="text-ink">许可</strong>，不是命令——要不要查仍由
              AI 判断。
            </>
          )}
        </div>
      </div>
      <button
        type="button"
        role="switch"
        aria-checked={webOn}
        onClick={() => onToggleWeb(!webOn)}
        data-tip={
          webOn
            ? "关掉联网：下一句起不再发任何联网请求"
            : "打开联网：允许 AI 为答好问题去查资料"
        }
        className={`relative h-5 w-9 shrink-0 cursor-pointer rounded-full border transition-colors ${
          webOn ? "border-accent bg-accent" : "border-line bg-line/60"
        }`}
      >
        <span
          className={`absolute top-0.5 h-3.5 w-3.5 rounded-full bg-white shadow transition-all ${
            webOn ? "left-[18px]" : "left-0.5"
          }`}
        />
      </button>
    </section>
  );

  if (!state) {
    return (
      <div>
        <PaneHeading title="联网设置" desc={description} />
        <div className="space-y-5">
          {switchCard}
          <div className="rounded-lg border border-line/60 bg-panel/50 px-3 py-2.5 text-[11px] text-muted">
            联网来源：没读到状态。重开一下应用试试。
          </div>
        </div>
      </div>
    );
  }

  const searchProviders = state.providers.filter((p) =>
    p.capabilities.includes("search"),
  );
  const fetchProviders = state.providers.filter((p) =>
    p.capabilities.includes("fetch"),
  );
  // 内置服务商不需要配置；其余都列出来——云端要 Key，自建 SearXNG 只填地址。
  const configurable = state.providers.filter((p) => !p.builtin);
  // 用最新的快照渲染窗口：保存后能立刻看到「已配置」和新的地址。
  const configuring =
    configurable.find((p) => p.id === configuringId) ?? null;

  return (
    <div>
      <PaneHeading title="联网设置" desc={description} />

      <div className="space-y-5">
        {/* 开关放在来源上面：关着的时候下面两个槽位配了也用不上，先说总闸。 */}
        {switchCard}

        <section className="space-y-4 rounded-lg border border-line/60 bg-panel/60 p-3.5">
          <SourceRow
            title="搜索来源"
            desc="给出标题、网址和摘要。只有搜索能力的服务商也只会出现在这一栏。"
            providers={searchProviders}
            value={state.searchProviderId}
            error={state.searchError}
            busy={busy}
            onPick={(id) =>
              void run(() => api.setWebSource("search", id))
            }
          />
          <div className="border-t border-line/60" />
          <SourceRow
            title="抓取来源"
            desc="打开搜索给出的网址，读回正文。它只抓单页，不跟链接。"
            providers={fetchProviders}
            value={state.fetchProviderId}
            error={state.fetchError}
            busy={busy}
            onPick={(id) => void run(() => api.setWebSource("fetch", id))}
          />
        </section>

        {configurable.length > 0 && (
          <section className="rounded-lg border border-line/60 bg-panel/60 p-3.5">
            <button
              onClick={() => setProvidersOpen((v) => !v)}
              className="flex w-full cursor-pointer items-center gap-1.5 text-left"
              aria-expanded={providersOpen}
              data-tip={providersOpen ? "收起" : "展开"}
            >
              <ChevronDown
                className={`h-3.5 w-3.5 text-muted transition-transform ${
                  providersOpen ? "" : "-rotate-90"
                }`}
              />
              <span className="text-[13px] font-medium">服务商</span>
              <span className="text-[11px] text-muted">
                云端和自建服务，点开单独配置
              </span>
            </button>

            {providersOpen && (
              <div className="mt-2.5 space-y-1.5">
                {configurable.map((p) => (
                  <ProviderRow
                    key={p.id}
                    provider={p}
                    busy={busy}
                    selected={
                      state.searchProviderId === p.id ||
                      state.fetchProviderId === p.id
                    }
                    onOpen={() => setConfiguringId(p.id)}
                    onReset={() => resetProvider(p.id)}
                  />
                ))}
              </div>
            )}
          </section>
        )}

        <ExtractorCard endpoints={endpoints} />

        {error && (
          <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
            {error}
          </div>
        )}
      </div>

      {configuring && (
        <ProviderConfigDialog
          provider={configuring}
          onChanged={setState}
          onClose={() => setConfiguringId(null)}
        />
      )}
    </div>
  );
}

/**
 * 「服务商」列表里的一行。左边整块点开配置窗口；最右边「配置」旁边是「重置」。
 * 重置不可恢复，所以先在行内展开一次确认，不另开窗口。
 */
function ProviderRow({
  provider,
  busy,
  selected,
  onOpen,
  onReset,
}: {
  provider: WebProviderInfo;
  busy: boolean;
  /** 它正被用作搜索或抓取来源；重置后槽位会显示「不可用」。 */
  selected: boolean;
  onOpen: () => void;
  /** 成功返回 true，行内确认块据此收起。 */
  onReset: () => Promise<boolean>;
}) {
  const [confirming, setConfirming] = useState(false);
  const caps = provider.capabilities.map((r) => ROLE_LABEL[r]).join(" / ");

  async function reset() {
    if (await onReset()) setConfirming(false);
  }

  return (
    <div className="rounded-lg border border-line/60 bg-panel hover:border-accent">
      <div className="flex items-center gap-3 px-3 py-2">
        <button
          onClick={onOpen}
          className="flex min-w-0 flex-1 cursor-pointer items-center gap-3 text-left"
        >
          <div className="min-w-0 flex-1">
            <div className="flex items-center gap-2">
              <span className="truncate text-[13px]">{provider.label}</span>
              <span className="shrink-0 rounded bg-accent-soft px-1.5 text-[11px] text-accent">
                {caps}
              </span>
              <span
                className={`shrink-0 text-[11px] ${
                  provider.configured ? "text-muted" : "text-danger"
                }`}
              >
                {provider.configured ? "已配置" : "未配置"}
              </span>
            </div>
            <div className="truncate text-[11px] text-muted">
              {provider.baseUrl ||
                (provider.id.startsWith("custom:")
                  ? "还没有填写请求配置"
                  : "还没有填写服务地址")}
            </div>
          </div>
          <span className="shrink-0 text-[12px] text-accent">配置</span>
        </button>
        {provider.hasConfig && (
          <button
            onClick={() => setConfirming((v) => !v)}
            disabled={busy}
            className="shrink-0 cursor-pointer text-[12px] text-danger hover:underline disabled:cursor-not-allowed disabled:opacity-50"
          >
            重置
          </button>
        )}
      </div>

      {confirming && (
        <div className="border-t border-line/60 px-3 py-2 text-[11px] leading-relaxed text-danger">
          <div>
            重置会删掉已保存的
            {provider.id.startsWith("custom:")
              ? "请求模板和 Key"
              : provider.needsKey
                ? " Key 和服务地址"
                : "服务地址"}
            ，回到未配置状态。
          </div>
          {selected && (
            <div>
              它现在正被用作联网来源；重置后那个槽位会显示「不可用」，需要另选一个。
            </div>
          )}
          <div className="mt-1.5 flex items-center gap-2">
            <button
              onClick={() => void reset()}
              disabled={busy}
              className="cursor-pointer rounded bg-danger px-2.5 py-1 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50"
            >
              确认重置
            </button>
            <button
              onClick={() => setConfirming(false)}
              disabled={busy}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-ink hover:border-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              取消
            </button>
          </div>
        </div>
      )}
    </div>
  );
}

function providerStatus(p: WebProviderInfo | undefined): string {
  if (!p) return "这个来源已经不存在了，重新选一个。";
  if (p.builtin) return "内置服务，不需要配置。";
  if (p.id.startsWith("custom:")) {
    if (!p.configured) return "还没填请求配置，先在下面配好再选它。";
    return p.credentialSource === "own"
      ? "已配置 · 自定义请求模板（带 Key）。"
      : "已配置 · 自定义请求模板。";
  }
  if (!p.configured) {
    return p.needsKey
      ? "还没配置 Key，先在下面配好再选它。"
      : "还没填服务地址，先在下面配好再选它。";
  }
  if (!p.needsKey) return "已配置 · 不需要 Key。";
  if (p.credentialSource === "endpoint") {
    return `已配置 · 借用模型服务商「${
      p.credentialEndpoint?.label ?? "同厂商服务商"
    }」的 Key。`;
  }
  return "已配置 · 使用自己的 Key。";
}

function SourceRow({
  title,
  desc,
  providers,
  value,
  error,
  busy,
  onPick,
}: {
  title: string;
  desc: string;
  providers: WebProviderInfo[];
  value: string;
  error: string | null;
  busy: boolean;
  onPick: (id: string) => void;
}) {
  const active = providers.find((p) => p.id === value);
  const bad = error !== null || !active || !active.configured;
  return (
    <div className="flex items-start gap-3">
      <div className="w-[72px] shrink-0 pt-1.5 text-[13px] font-medium">
        {title}
      </div>
      <div className="min-w-0 flex-1">
        <ProviderPicker
          providers={providers}
          value={value}
          disabled={busy}
          onPick={onPick}
        />
        <div className="mt-1 text-[11px] leading-relaxed text-muted">{desc}</div>
        <div
          className={`mt-1 text-[11px] leading-relaxed ${
            bad ? "text-danger" : "text-muted"
          }`}
        >
          {error ?? providerStatus(active)}
        </div>
      </div>
    </div>
  );
}

interface PickerPos {
  left: number;
  width: number;
  top?: number;
  bottom?: number;
}

/**
 * 服务商下拉框。
 *
 * 和 `ModelPicker` 一样用 portal + fixed：设置窗口的内容区是 `overflow-y-auto`，
 * 直接 absolute 会被裁掉。选项少，不做搜索框。
 */
function ProviderPicker({
  providers,
  value,
  disabled,
  onPick,
}: {
  providers: WebProviderInfo[];
  value: string;
  disabled: boolean;
  onPick: (id: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<PickerPos | null>(null);

  const updatePosition = useCallback(() => {
    const btn = btnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const margin = 8;
    const gap = 4;
    const width = Math.min(260, window.innerWidth - margin * 2);
    const left = Math.min(
      Math.max(rect.left, margin),
      Math.max(margin, window.innerWidth - width - margin),
    );
    const below = window.innerHeight - rect.bottom - gap - margin;
    const above = rect.top - gap - margin;
    const flip = below < 140 && above > below;
    const next: PickerPos = flip
      ? { left, width, bottom: window.innerHeight - rect.top + gap }
      : { left, width, top: rect.bottom + gap };
    setPos((prev) =>
      prev &&
      prev.left === next.left &&
      prev.width === next.width &&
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
      if (!btnRef.current?.contains(target) && !popRef.current?.contains(target)) {
        setOpen(false);
      }
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  const active = providers.find((p) => p.id === value);
  const label = active?.label ?? "来源已失效";

  return (
    <div className="relative">
      <button
        ref={btnRef}
        disabled={disabled}
        onClick={() => setOpen((o) => !o)}
        className="flex max-w-[280px] cursor-pointer items-center gap-2 rounded border border-line px-2.5 py-1 text-[13px] hover:border-accent disabled:cursor-not-allowed disabled:opacity-50"
      >
        <span className="truncate">{label}</span>
        {!active && (
          <span className="shrink-0 text-[11px] text-danger">不可用</span>
        )}
        {active?.builtin && (
          <span className="shrink-0 rounded bg-accent-soft px-1.5 text-[11px] text-accent">
            内置
          </span>
        )}
        <ChevronDown className="h-3 w-3 shrink-0 text-muted" />
      </button>

      {open &&
        pos &&
        createPortal(
          <div
            ref={popRef}
            className="fixed z-50"
            style={{
              left: pos.left,
              top: pos.top,
              bottom: pos.bottom,
              width: pos.width,
            }}
          >
            <PopMenu onClose={() => setOpen(false)} label="联网服务商">
              {providers.map((p) => (
                <PopMenuItem
                  key={p.id}
                  checked={p.id === value}
                  disabled={!p.configured}
                  onClick={() => {
                    onPick(p.id);
                    setOpen(false);
                  }}
                >
                  {p.label}
                  {p.builtin
                    ? " · 内置"
                    : p.configured
                      ? ""
                      : " · 未配置"}
                </PopMenuItem>
              ))}
            </PopMenu>
          </div>,
          document.body,
        )}
    </div>
  );
}

/**
 * 服务商的配置窗口。从「服务商」列表点进来，是一个盖在设置上的独立弹窗——
 * 以后新增的服务商也共用这一个窗口，不需要往设置页里再塞一块表单。
 */
function ProviderConfigDialog({
  provider,
  onChanged,
  onClose,
}: {
  provider: WebProviderInfo;
  onChanged: (state: WebState) => void;
  onClose: () => void;
}) {
  // Esc 只关这一层。设置窗口自己的 Esc 在 App 那边监听冒泡，这里用捕获阶段
  // 截住，否则一按 Esc 会把整个设置关掉。
  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if (e.key === "Escape") {
        e.stopImmediatePropagation();
        onClose();
      }
    }
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  const caps = provider.capabilities.map((r) => ROLE_LABEL[r]).join(" / ");

  return createPortal(
    <div
      className="dialog-backdrop fixed inset-0 z-50 flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="dialog-card max-h-full w-[520px] max-w-full overflow-y-auto rounded-xl border border-line bg-canvas p-5 shadow-2xl">
        <div className="mb-3 flex items-start justify-between gap-3">
          <div>
            <div className="flex items-center gap-2">
              <span className="text-[15px] font-semibold">{provider.label}</span>
              <span className="rounded bg-accent-soft px-1.5 text-[11px] text-accent">
                {caps}
              </span>
              <span
                className={`text-[11px] ${
                  provider.configured ? "text-muted" : "text-danger"
                }`}
              >
                {provider.configured ? "已配置" : "未配置"}
              </span>
            </div>
            <div className="mt-1 text-[11px] leading-relaxed text-muted">
              保存后回到联网设置，就能在搜索/抓取来源里选它。
            </div>
          </div>
          <button
            onClick={onClose}
            className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
            data-tip="关闭（Esc）"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>

        {provider.id.startsWith("custom:") ? (
          <CustomProviderForm provider={provider} onChanged={onChanged} />
        ) : (
          <ProviderConfigForm provider={provider} onChanged={onChanged} />
        )}
      </div>
    </div>,
    document.body,
  );
}

/**
 * 服务商配置的表单本体。内置服务商没有配置，不会进这个组件。
 *
 * Key 有两种来源：自己填，或借用同厂商 AI 接入点的 Key（DeepSeek 对话和
 * 搜索共用一个账号）。后台只接受二者之一，所以界面也做成二选一。
 */
function headersToText(headers: Record<string, string>): string {
  return Object.entries(headers)
    .map(([name, value]) => `${name}: ${value}`)
    .join("\n");
}

/**
 * 自定义服务商的配置：一份请求声明。
 *
 * 表单覆盖「地址 / 头 / 体 / 字段路径」这四件事；结构化不了的情况（分页、
 * 签名等）走「高级模式」直接写 JSON。两边都由后端统一校验，前端不重复判一遍。
 */
function CustomProviderForm({
  provider,
  onChanged,
}: {
  provider: WebProviderInfo;
  onChanged: (state: WebState) => void;
}) {
  const role = provider.capabilities[0];
  const spec = provider.custom;
  const [advanced, setAdvanced] = useState(false);
  const [method, setMethod] = useState<CustomWebSpec["method"]>(
    spec?.method ?? "GET",
  );
  const [url, setUrl] = useState(spec?.url ?? "");
  const [headers, setHeaders] = useState(headersToText(spec?.headers ?? {}));
  const [body, setBody] = useState(spec?.body ?? "");
  const [hits, setHits] = useState(spec?.response.hits ?? "");
  const [contentPath, setContentPath] = useState(spec?.response.text ?? "");
  const [titlePath, setTitlePath] = useState(spec?.response.title ?? "");
  const [urlPath, setUrlPath] = useState(spec?.response.url ?? "");
  const [snippetPath, setSnippetPath] = useState(spec?.response.snippet ?? "");
  const [raw, setRaw] = useState("");
  const [apiKey, setApiKey] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  const headerLines = headers
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  const badHeader = headerLines.find((line) => !line.includes(":"));
  const usesKey = [url, headers, body].some((text) => text.includes("${key}"));
  const hasSavedKey = provider.credentialSource === "own";
  const requiredFilled =
    role === "search"
      ? hits.trim() !== "" && urlPath.trim() !== ""
      : contentPath.trim() !== "";

  function draft(): string {
    const parsed: Record<string, string> = {};
    for (const line of headerLines) {
      const cut = line.indexOf(":");
      if (cut <= 0) continue;
      parsed[line.slice(0, cut).trim()] = line.slice(cut + 1).trim();
    }
    const response =
      role === "search"
        ? {
            hits: hits.trim() || undefined,
            title: titlePath.trim() || undefined,
            url: urlPath.trim() || undefined,
            snippet: snippetPath.trim() || undefined,
          }
        : {
            text: contentPath.trim() || undefined,
            title: titlePath.trim() || undefined,
          };
    return JSON.stringify({
      method,
      url: url.trim(),
      headers: parsed,
      ...(body.trim() ? { body } : {}),
      response,
    });
  }

  function applySpec(next: CustomWebSpec) {
    setMethod(next.method ?? "GET");
    setUrl(next.url ?? "");
    setHeaders(headersToText(next.headers ?? {}));
    setBody(next.body ?? "");
    setHits(next.response?.hits ?? "");
    setContentPath(next.response?.text ?? "");
    setTitlePath(next.response?.title ?? "");
    setUrlPath(next.response?.url ?? "");
    setSnippetPath(next.response?.snippet ?? "");
  }

  function toggleAdvanced(next: boolean) {
    setError(null);
    if (next) {
      setRaw(JSON.stringify(JSON.parse(draft()), null, 2));
      setAdvanced(true);
      return;
    }
    try {
      applySpec(JSON.parse(raw) as CustomWebSpec);
      setAdvanced(false);
    } catch {
      setError("高级模式里的 JSON 还没写完，先修好再切回表单。");
    }
  }

  const canSave = advanced
    ? raw.trim() !== ""
    : url.trim() !== "" &&
      requiredFilled &&
      !badHeader &&
      (!usesKey || hasSavedKey || apiKey.trim() !== "");

  async function save() {
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const next = await api.setWebProviderConfig(provider.id, {
        apiKey: apiKey.trim() || null,
        custom: advanced ? raw : draft(),
      });
      setApiKey("");
      onChanged(next);
      setNote("已保存。");
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function test(target: WebRole) {
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      setNote(await api.testWebProvider(provider.id, target));
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="space-y-3">
      <div className="text-[11px] leading-relaxed text-muted">
        占位符只有三个：<code>{"${key}"}</code>、<code>{"${query}"}</code>、
        <code>{"${url}"}</code>。地址的域名部分必须固定；返回必须是 JSON，
        字段路径用 JSON 指针（以 <code>/</code> 开头，例如 <code>/data/results</code>）。
      </div>

      {advanced ? (
        <Field label="请求声明（JSON）">
          <textarea
            value={raw}
            onChange={(e) => setRaw(e.target.value)}
            rows={14}
            spellCheck={false}
            className="w-full resize-y bg-transparent font-mono text-[11px] outline-none"
          />
        </Field>
      ) : (
        <>
          <div className="grid grid-cols-[96px_1fr] gap-2">
            <Field label="请求方式">
              <select
                value={method}
                onChange={(e) =>
                  setMethod(e.target.value as CustomWebSpec["method"])
                }
                className="w-full cursor-pointer bg-transparent outline-none"
              >
                {(["GET", "POST", "PUT", "PATCH", "DELETE"] as const).map(
                  (m) => (
                    <option key={m} value={m}>
                      {m}
                    </option>
                  ),
                )}
              </select>
            </Field>
            <Field label="请求地址">
              <input
                value={url}
                onChange={(e) => setUrl(e.target.value)}
                placeholder={
                  role === "search"
                    ? "https://api.example.com/search?q=${query}"
                    : "https://api.example.com/read"
                }
                className="w-full bg-transparent outline-none placeholder:text-muted/70"
              />
            </Field>
          </div>

          <Field label="请求头（每行一个：Name: value）">
            <textarea
              value={headers}
              onChange={(e) => setHeaders(e.target.value)}
              rows={2}
              spellCheck={false}
              placeholder={"Authorization: Bearer ${key}"}
              className="w-full resize-y bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
            />
          </Field>
          {badHeader && (
            <div className="text-[11px] text-danger">
              这一行没有冒号，写成「Name: value」：{badHeader}
            </div>
          )}

          <Field label={method === "GET" ? "请求体（GET 可留空）" : "请求体"}>
            <textarea
              value={body}
              onChange={(e) => setBody(e.target.value)}
              rows={2}
              spellCheck={false}
              placeholder={
                role === "search"
                  ? '{"q":"${query}"}'
                  : '{"url":"${url}"}'
              }
              className="w-full resize-y bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
            />
          </Field>

          {role === "search" ? (
            <>
              <div className="grid grid-cols-2 gap-2">
                <Field label="结果数组路径">
                  <input
                    value={hits}
                    onChange={(e) => setHits(e.target.value)}
                    placeholder="/results"
                    className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
                  />
                </Field>
                <Field label="网址路径">
                  <input
                    value={urlPath}
                    onChange={(e) => setUrlPath(e.target.value)}
                    placeholder="/url"
                    className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
                  />
                </Field>
                <Field label="标题路径（可选）">
                  <input
                    value={titlePath}
                    onChange={(e) => setTitlePath(e.target.value)}
                    placeholder="/title"
                    className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
                  />
                </Field>
                <Field label="摘要路径（可选）">
                  <input
                    value={snippetPath}
                    onChange={(e) => setSnippetPath(e.target.value)}
                    placeholder="/snippet"
                    className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
                  />
                </Field>
              </div>
            </>
          ) : (
            <div className="grid grid-cols-2 gap-2">
              <Field label="正文路径">
                <input
                  value={contentPath}
                  onChange={(e) => setContentPath(e.target.value)}
                  placeholder="/content"
                  className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
                />
              </Field>
              <Field label="标题路径（可选）">
                <input
                  value={titlePath}
                  onChange={(e) => setTitlePath(e.target.value)}
                  placeholder="/title"
                  className="w-full bg-transparent font-mono text-[11px] outline-none placeholder:text-muted/70"
                />
              </Field>
            </div>
          )}
        </>
      )}

      <Field label={provider.keyOptional ? "API Key（可选）" : "API Key"}>
        <input
          type="password"
          value={apiKey}
          onChange={(e) => setApiKey(e.target.value)}
          placeholder={
            hasSavedKey ? "已保存，留空则不改" : "声明里用到 ${key} 时必填"
          }
          className="w-full bg-transparent outline-none placeholder:text-muted/70"
        />
      </Field>

      <label className="flex cursor-pointer items-center gap-2 text-[12px]">
        <input
          type="checkbox"
          checked={advanced}
          onChange={(e) => toggleAdvanced(e.target.checked)}
        />
        <span>高级模式：直接编辑 JSON</span>
      </label>

      <div className="flex flex-wrap items-center gap-3">
        <button
          onClick={() => void save()}
          disabled={busy || !canSave}
          className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
        >
          保存
        </button>
        {provider.capabilities.map((target) => (
          <button
            key={target}
            onClick={() => void test(target)}
            disabled={busy || !provider.configured}
            className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
          >
            测试{ROLE_LABEL[target]}
          </button>
        ))}
        <span className="text-[11px] text-muted">
          {!canSave
            ? advanced
              ? "先填写 JSON。"
              : badHeader
                ? "先修好请求头的格式。"
                : usesKey && !hasSavedKey && apiKey.trim() === ""
                  ? "声明里用到了 ${key}，先填 Key。"
                  : "先填请求地址和必需的字段路径。"
            : "测试会真发一次请求，可能产生费用。"}
        </span>
      </div>

      {note && (
        <div className="selectable whitespace-pre-wrap break-words rounded border border-line bg-panel px-2.5 py-1.5 text-[11px] text-muted">
          {note}
        </div>
      )}
      {error && (
        <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
          {error}
        </div>
      )}
    </div>
  );
}

function ProviderConfigForm({
  provider,
  onChanged,
}: {
  provider: WebProviderInfo;
  onChanged: (state: WebState) => void;
}) {
  const [baseUrl, setBaseUrl] = useState(provider.baseUrl);
  const [apiKey, setApiKey] = useState("");
  // 借用的接入点可能已经被删掉（`credentialSource` 还记着 endpoint，但找不到
  // 可借的对象）。这时不能继续停在「借用」上，否则 Key 输入框会被藏起来，
  // 用户没法换成自己的 Key。
  const [useEndpoint, setUseEndpoint] = useState(
    provider.credentialSource === "endpoint" && provider.credentialEndpoint !== null,
  );
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  // 保存后后台会把地址规范化再回传；用新的值刷新草稿，但 Key 输入框保持清空。
  useEffect(() => {
    setBaseUrl(provider.baseUrl);
    setUseEndpoint(
      provider.credentialSource === "endpoint" &&
        provider.credentialEndpoint !== null,
    );
  }, [provider.baseUrl, provider.credentialSource, provider.credentialEndpoint?.id]);

  // 不需要 Key 的服务（SearXNG）只保存地址，表单里不出现 Key/借用。
  const keyless = !provider.needsKey;
  const borrowing =
    !keyless && useEndpoint && provider.credentialEndpoint !== null;
  // 从「借用接入点」切回自己的 Key 时必须真的填一把；否则后台会保持原来的
  // 借用关系，用户按了保存却看不出任何变化。
  const canSave = keyless
    ? baseUrl.trim() !== ""
    : borrowing || apiKey.trim() !== "" || provider.credentialSource === "own";

  async function save() {
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const next = await api.setWebProviderConfig(provider.id, {
        // 借用 Key 时地址固定回官方默认值：这个 Key 只能发给这家厂商。
        baseUrl: borrowing ? null : baseUrl.trim() || null,
        apiKey: keyless || borrowing ? null : apiKey.trim() || null,
        endpointId: borrowing ? provider.credentialEndpoint!.id : null,
      });
      setApiKey("");
      onChanged(next);
      setNote("已保存。");
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function test(role: WebRole) {
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const msg = await api.testWebProvider(provider.id, role);
      setNote(msg);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="space-y-3">
        <Field label="服务地址">
          <input
            value={baseUrl}
            onChange={(e) => setBaseUrl(e.target.value)}
            disabled={borrowing}
            placeholder={provider.needsBaseUrl ? "http://127.0.0.1:8080" : "https://…"}
            className="w-full bg-transparent outline-none placeholder:text-muted/70 disabled:opacity-50"
          />
        </Field>

        {provider.note && (
          <div className="text-[11px] leading-relaxed text-muted">
            {provider.note}
          </div>
        )}

        {!keyless && provider.credentialEndpoint && (
          <label className="flex cursor-pointer items-center gap-2 text-[12px]">
            <input
              type="checkbox"
              checked={useEndpoint}
              onChange={(e) => {
                setUseEndpoint(e.target.checked);
                setApiKey("");
                setError(null);
              }}
            />
            <span>
              借用「模型」里「{provider.credentialEndpoint.label}」的 Key
              <span className="text-muted">（同一家服务商，不用再填一遍）</span>
            </span>
          </label>
        )}

        {provider.credentialSource === "endpoint" &&
          provider.credentialEndpoint === null && (
            <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] leading-relaxed text-danger">
              原来借用的模型服务商已经不在了。请改填自己的 Key，或去「模型」里
              重新配一个同厂商的服务商。
            </div>
          )}

        {!keyless && (!useEndpoint || provider.credentialEndpoint === null) && (
          <Field label="API Key">
            <input
              type="password"
              value={apiKey}
              onChange={(e) => setApiKey(e.target.value)}
              placeholder={
                provider.credentialSource === "own"
                  ? "已保存，留空则不改"
                  : "sk-…"
              }
              className="w-full bg-transparent outline-none placeholder:text-muted/70"
            />
          </Field>
        )}

        <div className="flex flex-wrap items-center gap-3">
          <button
            onClick={() => void save()}
            disabled={busy || !canSave}
            className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
          >
            保存
          </button>
          {provider.capabilities.map((role) => (
            <button
              key={role}
              onClick={() => void test(role)}
              disabled={busy || !provider.configured}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
            >
              测试{ROLE_LABEL[role]}
            </button>
          ))}
          <span className="text-[11px] text-muted">
            {!canSave
              ? keyless
                ? "先填服务地址再保存。"
                : "改用自己的 Key 时，先填 Key 再保存。"
              : "测试会真发一次请求，可能产生费用。"}
          </span>
        </div>

        {note && (
          <div className="selectable whitespace-pre-wrap break-words rounded border border-line bg-panel px-2.5 py-1.5 text-[11px] text-muted">
            {note}
          </div>
        )}
        {error && (
          <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
            {error}
          </div>
        )}
    </div>
  );
}

/**
 * 联网时用的提炼模型。
 *
 * 和搜索/抓取来源不同，这一步是**可选**的：从用户已经配好的接入点里选，
 * 不配就由当前对话主模型自己读抓回来的正文，联网照常能用。
 */
function ExtractorCard({ endpoints }: { endpoints: Endpoint[] }) {
  const [state, setState] = useState<WebState | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    void api
      .getWebState()
      .then(setState)
      .catch((e) => setError(errText(e)));
  }, []);

  async function run(fn: () => Promise<WebState>) {
    setBusy(true);
    setError(null);
    try {
      setState(await fn());
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  if (!state) {
    return (
      <div className="rounded-lg border border-line/60 bg-panel/50 px-3 py-2.5 text-[11px] text-muted">
        提炼模型：没读到状态。重开一下应用试试。
      </div>
    );
  }

  return (
    <section className="rounded-lg border border-line/60 bg-panel/60 p-3.5">
      <div className="mb-1.5 text-[13px] font-medium">提炼模型（可选）</div>
      <div className="mb-2 text-[11px] leading-relaxed text-muted">
        查回来的网页先交给它压成要点，再交给对话模型；
        <strong className="text-ink">没设置时这一步直接由对话模型完成</strong>。
      </div>

      <div className="flex items-center gap-2">
        <ModelPicker
          endpoints={endpoints}
          activeEndpointId={state.extractor?.endpointId ?? null}
          activeModel={state.extractor?.model ?? null}
          emptyLabel="未设置（用对话模型）"
          align="left"
          // 提炼也是走 `/chat/completions` 的，画图/视频模型在这里同样会 400。
          excludeKinds={["image", "video"]}
          disabled={busy}
          useDirectory
          onPick={(endpointId, model) =>
            void run(() => api.setWebExtract(endpointId, model))
          }
        />
        {state.extractor && (
          <button
            onClick={() => void run(() => api.setWebExtract(null, null))}
            disabled={busy}
            className="shrink-0 cursor-pointer text-[12px] text-muted hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
          >
            改回默认（用对话模型）
          </button>
        )}
      </div>

      {error && (
        <div className="mt-2 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-1.5 text-[11px] text-danger">
          {error}
        </div>
      )}
    </section>
  );
}

// ─────────────────────────── 表单 ───────────────────────────

function EndpointForm({
  initial,
  endpoints,
  onCancel,
  onSaved,
}: {
  initial: Endpoint | null;
  /** 已有服务商：新增第三方时要把「已经配过的那家」排除掉。 */
  endpoints: Endpoint[];
  onCancel: () => void;
  onSaved: (ep: Endpoint) => void;
}) {
  const editing = initial !== null;
  // 新增时用顶部两个标签切换「第三方模型服务商 / 自定义模型 API」；
  // 编辑时类型已经定了，不再显示标签（用户 2026-12-01 定）。
  const [tab, setTab] = useState<"third_party" | "custom">(
    initial && initial.kind !== "third_party" ? "custom" : "third_party",
  );
  const [catalog, setCatalog] = useState<ProviderCatalogEntry[] | null>(null);
  const [catalogError, setCatalogError] = useState<string | null>(null);

  useEffect(() => {
    let alive = true;
    api
      .listProviderCatalog()
      .then((list) => {
        if (alive) setCatalog(list);
      })
      .catch((e) => {
        if (alive) setCatalogError(errText(e));
      });
    return () => {
      alive = false;
    };
  }, []);

  if (editing) {
    return initial.kind === "third_party" ? (
      <ThirdPartyProviderForm
        initial={initial}
        endpoints={endpoints}
        catalog={catalog}
        catalogError={catalogError}
        onCancel={onCancel}
        onSaved={onSaved}
      />
    ) : (
      <CustomApiForm
        initial={initial}
        catalog={catalog}
        endpoints={endpoints}
        onCancel={onCancel}
        onSaved={onSaved}
      />
    );
  }

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="shrink-0 px-5 pt-5">
        <div className="inline-flex rounded-lg bg-panel p-1">
          {(
            [
              ["third_party", "第三方模型服务商"],
              ["custom", "自定义模型 API"],
            ] as const
          ).map(([id, label]) => (
            <button
              key={id}
              onClick={() => setTab(id)}
              className={`cursor-pointer rounded-md px-4 py-[5px] text-[12px] ${
                tab === id
                  ? "border border-line/60 bg-canvas font-medium text-ink shadow-sm"
                  : "border border-transparent text-muted hover:text-ink"
              }`}
            >
              {label}
            </button>
          ))}
        </div>
      </div>

      {/* 两个表单都保持挂载：来回切标签时已经填的内容不会丢。 */}
      <div
        className={
          tab === "third_party" ? "flex min-h-0 flex-1 flex-col" : "hidden"
        }
      >
        <ThirdPartyProviderForm
          initial={null}
          endpoints={endpoints}
          catalog={catalog}
          catalogError={catalogError}
          onCancel={onCancel}
          onSaved={onSaved}
        />
      </div>
      <div
        className={tab === "custom" ? "flex min-h-0 flex-1 flex-col" : "hidden"}
      >
        <CustomApiForm
          initial={null}
          catalog={catalog}
          endpoints={endpoints}
          onCancel={onCancel}
          onSaved={onSaved}
        />
      </div>
    </div>
  );
}

/** 下拉浮层的视口坐标；`top`/`bottom` 二选一，下面放不下时贴着控件上沿。 */
interface SelectMenuPos {
  left: number;
  width: number;
  maxHeight: number;
  top?: number;
  bottom?: number;
}

/**
 * 第三方服务商的「服务商」选择框。
 *
 * 不用原生 `<select>`：系统弹层跟界面是两套风格，宽度也定不住。按用户给的
 * 参考图做成独立控件——固定宽度不铺满整行、行高和字号更大、右侧 chevron；
 * 点开后是宽度跟随控件的浮层清单，可滚动，空间不够时向上翻。
 */
function ProviderSelect({
  entries,
  value,
  loading,
  error,
  onChange,
}: {
  /** 还没配置过的内置服务商（已经配过的由调用方先排除）。 */
  entries: ProviderCatalogEntry[];
  value: string | null;
  loading: boolean;
  /** 读取维护表失败时的提示；有值时控件不可用。 */
  error: string | null;
  onChange: (entry: ProviderCatalogEntry) => void;
}) {
  const [open, setOpen] = useState(false);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<SelectMenuPos | null>(null);

  const selected = entries.find((e) => e.id === value) ?? null;
  const label = loading
    ? "正在读取服务商列表…"
    : error
      ? "读取服务商失败"
      : (selected?.name ?? "请选择服务商");
  const disabled = loading || error !== null;

  const updatePosition = useCallback(() => {
    const btn = btnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const margin = 8;
    const gap = 4;
    const width = rect.width;
    const left = Math.min(
      Math.max(rect.left, margin),
      Math.max(margin, window.innerWidth - width - margin),
    );
    const below = window.innerHeight - rect.bottom - gap - margin;
    const above = rect.top - gap - margin;
    // 下面放不下、上面更宽裕时才往上翻；清单最高 320px，超出滚动。
    const flip = below < 180 && above > below;
    const maxHeight = Math.max(120, Math.min(flip ? above : below, 320));
    const next: SelectMenuPos = flip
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
      if (
        !btnRef.current?.contains(target) &&
        !popRef.current?.contains(target)
      ) {
        setOpen(false);
      }
    }
    function onKey(e: KeyboardEvent) {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      setOpen(false);
    }
    document.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKey, true);
    };
  }, [open]);

  return (
    <>
      <button
        ref={btnRef}
        type="button"
        disabled={disabled}
        onClick={() => {
          if (disabled) return;
          setOpen((o) => !o);
        }}
        className={`flex h-10 w-80 max-w-full items-center gap-2 rounded-md border border-line bg-panel px-3 text-[13px] outline-none ${
          disabled
            ? "cursor-not-allowed text-muted opacity-70"
            : "cursor-pointer text-ink hover:border-accent focus-visible:border-accent"
        }`}
      >
        <span className="min-w-0 flex-1 truncate text-left">{label}</span>
        <ChevronDown
          className={`h-3.5 w-3.5 shrink-0 text-muted transition-transform ${
            open ? "rotate-180" : ""
          }`}
        />
      </button>

      {open &&
        pos &&
        createPortal(
          <div
            ref={popRef}
            className="fixed z-50"
            style={{
              left: pos.left,
              top: pos.top,
              bottom: pos.bottom,
              width: pos.width,
            }}
          >
            <PopMenu>
              <div
                className="overflow-y-auto py-0.5"
                style={{ maxHeight: pos.maxHeight }}
              >
                {entries.length === 0 ? (
                  <div className="px-3 py-2 text-[12px] leading-relaxed text-muted">
                    内置服务商都配置过了，可改用自定义模型 API。
                  </div>
                ) : (
                  entries.map((e) => (
                    <button
                      key={e.id}
                      type="button"
                      onClick={() => {
                        onChange(e);
                        setOpen(false);
                      }}
                      className={`flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-left text-[13px] outline-none ${
                        e.id === value
                          ? "bg-selected text-ink"
                          : "text-ink hover:bg-hover"
                      }`}
                    >
                      <span className="min-w-0 flex-1 truncate">{e.name}</span>
                      {e.id === value && (
                        <CheckIcon className="h-3.5 w-3.5 shrink-0 text-accent" />
                      )}
                    </button>
                  ))
                )}
              </div>
            </PopMenu>
          </div>,
          document.body,
        )}
    </>
  );
}

/** 第三方模型服务商：服务商、Key、默认收起的「自定义设置」（地址 + 模型目录）。 */
function ThirdPartyProviderForm({
  initial,
  endpoints,
  catalog,
  catalogError,
  onCancel,
  onSaved,
}: {
  initial: Endpoint | null;
  endpoints: Endpoint[];
  catalog: ProviderCatalogEntry[] | null;
  catalogError: string | null;
  onCancel: () => void;
  onSaved: (ep: Endpoint) => void;
}) {
  const editing = initial !== null;
  const [catalogId, setCatalogId] = useState<string | null>(initial?.id ?? null);
  const [name, setName] = useState(initial?.label ?? "");
  const [baseUrl, setBaseUrl] = useState(initial?.baseUrl ?? "");
  const [models, setModels] = useState<ProviderModel[]>(initial?.models ?? []);
  const [apiKey, setApiKey] = useState("");
  const [fetchOpen, setFetchOpen] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // 已经配置过的内置服务商不再出现在「新增」列表里：同一家只能配一次，
  // 要再加一把 Key 走自定义模型 API。
  const usedCatalogIds = new Set(
    endpoints
      .filter((ep) => ep.kind === "third_party" && ep.id !== initial?.id)
      .map((ep) => ep.id),
  );
  const availableCatalog = (catalog ?? []).filter(
    (e) => !usedCatalogIds.has(e.id),
  );
  const entry =
    catalog?.find((e) => e.id === (catalogId ?? initial?.id)) ?? null;

  function chooseCatalog(next: ProviderCatalogEntry) {
    setCatalogId(next.id);
    setName(next.name);
    setBaseUrl(next.baseUrl);
    // 默认填入该服务商在 `providers.json` 里维护的模型（用户 2026-12-20 定），
    // 不用先点「获取可用模型」再逐个添加；切换服务商时整体换成新服务商那份，
    // 不追加。复制一份，避免直接改到目录里的共享对象。
    setModels(next.models.map((m) => ({ ...m })));
    setApiKey("");
    setError(null);
  }

  // 内置目录回来以后默认选中第一个可用的服务商（现在只有 DeepSeek）。
  useEffect(() => {
    if (editing || catalogId || !catalog) return;
    const first = catalog.find((e) => !usedCatalogIds.has(e.id));
    if (first) chooseCatalog(first);
    // usedCatalogIds 每次渲染都是新 Set，这里只跟输入数据走。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [catalog, endpoints, editing, catalogId]);

  const effectiveName = name || entry?.name || initial?.label || "";
  const protocolForSave: Protocol =
    entry?.protocol ?? initial?.protocol ?? "openai";
  // 地址改动后留空保存会清掉已存 Key，提前给用户一句提示；真正的判断在后端。
  const addressChanged =
    editing &&
    comparableBaseUrl(baseUrl) !== comparableBaseUrl(initial?.baseUrl ?? "");

  async function doSave() {
    if (!catalogId) {
      setError("先选一个模型服务商。");
      return;
    }
    const modelError = validateProviderModels(models);
    if (modelError) {
      setError(modelError);
      return;
    }
    setSaving(true);
    setError(null);
    try {
      const ep = await api.saveProvider({
        id: initial?.id ?? null,
        catalogId,
        editing,
        kind: "third_party",
        name: effectiveName,
        baseUrl,
        protocol: protocolForSave,
        // 三态：没重填 = 不改（地址变了后端会清空旧 Key）；填了 = 换掉；
        // 新建留空 = 存空串。
        apiKey: apiKey.trim() ? apiKey.trim() : initial ? null : "",
        models: normalizedModels(models),
      });
      onSaved(ep);
    } catch (e) {
      setError(errText(e));
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {/* 内容多时这个框封顶到可用高度、框内滚动；底部按钮在框外，不会被内容
          盖住，也不随滚动移动。内容不够高时框按内容收缩，按钮紧跟其后。 */}
      <div className="min-h-0 overflow-y-auto">
        <div className="space-y-4 p-5">
          <div className="text-[11px] leading-relaxed text-muted">
            从内置目录中选择模型服务商。模型目录默认带上该服务商维护的模型，
            也可在下方继续获取或调整，填入 API 密钥后即可使用。
          </div>

          {catalogError && (
            <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
              读取内置服务商失败：{catalogError}
            </div>
          )}

          {editing ? (
            <Field label="服务商">
              <div className="flex items-center gap-2">
                <span className="text-[13px]">{effectiveName}</span>
                <span className="text-[11px] text-muted">
                  {initial?.id} · {protocolLabel(protocolForSave)}
                </span>
              </div>
            </Field>
          ) : (
            <div>
              <div className="mb-1 text-[11px] text-muted">服务商</div>
              <ProviderSelect
                entries={availableCatalog}
                value={catalogId}
                loading={catalog === null}
                error={catalogError}
                onChange={chooseCatalog}
              />
            </div>
          )}

          <ApiKeyField
            value={apiKey}
            onChange={setApiKey}
            stored={initial?.hasApiKey ?? false}
            addressChanged={addressChanged}
          />

          <details className="rounded border border-line/60 px-3 py-2">
            <summary className="cursor-pointer select-none text-[12px] text-muted">
              自定义设置
            </summary>
            <div className="mt-3 space-y-3">
              <Field label="API 地址">
                <input
                  value={baseUrl}
                  onChange={(e) => setBaseUrl(e.target.value)}
                  placeholder={entry?.baseUrl ?? "https://api.example.com"}
                  className="w-full bg-transparent outline-none placeholder:text-muted/70"
                />
              </Field>
              <div className="-mt-1.5 text-[11px] leading-relaxed text-muted">
                默认用服务商的官方地址。带不带 /v1 都行，整条接口地址会自动裁。
              </div>

              <div className="border-t border-line/50 pt-3">
                <ModelDirectory
                  models={models}
                  onChange={setModels}
                  onFetch={entry ? () => setFetchOpen(true) : undefined}
                  onRestore={() => {
                    setModels([]);
                    setError(null);
                  }}
                />
              </div>
            </div>
          </details>
        </div>
      </div>

      {/* 报错放在框外、按钮上面：按钮常驻可见，报错也得跟着常驻，不能被
          滚到看不见的地方。 */}
      {error && (
        <div className="shrink-0 px-5 pt-3">
          <FormError text={error} />
        </div>
      )}

      <FormFooter
        saving={saving}
        primaryLabel={editing ? "保存" : "保存"}
        onCancel={onCancel}
        onSave={() => void doSave()}
      />

      {fetchOpen && entry && (
        <FetchModelsDialog
          source={{
            kind: "catalog",
            providerName: effectiveName,
            models: entry.models,
          }}
          existing={models}
          onClose={() => setFetchOpen(false)}
          onAdd={(added) => setModels((list) => [...list, ...added])}
        />
      )}
    </div>
  );
}

/** 自定义模型 API：按参考图顺序排字段，模型目录直接显示在 Key 下面。 */
function CustomApiForm({
  initial,
  catalog,
  endpoints,
  onCancel,
  onSaved,
}: {
  initial: Endpoint | null;
  catalog: ProviderCatalogEntry[] | null;
  /** 已配置的服务商：新建时用来拦重复的 Provider ID。 */
  endpoints: Endpoint[];
  onCancel: () => void;
  onSaved: (ep: Endpoint) => void;
}) {
  const editing = initial !== null;
  const [providerId, setProviderId] = useState(initial?.id ?? "");
  const [name, setName] = useState(initial?.label ?? "");
  const [baseUrl, setBaseUrl] = useState(initial?.baseUrl ?? "");
  const [protocol, setProtocol] = useState<Protocol>(
    initial?.protocol ?? "openai",
  );
  const [apiKey, setApiKey] = useState("");
  const [models, setModels] = useState<ProviderModel[]>(initial?.models ?? []);
  const [fetchOpen, setFetchOpen] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // 地址改动后留空保存会清掉已存 Key，提前给用户一句提示；真正的判断在后端。
  const addressChanged =
    editing &&
    comparableBaseUrl(baseUrl) !== comparableBaseUrl(initial?.baseUrl ?? "");

  async function doSave() {
    if (!baseUrl.trim()) {
      setError("API 地址不能为空。");
      return;
    }
    const pid = providerId.trim();
    if (
      !editing &&
      pid &&
      (/[\s\x00-\x1f\x7f]/.test(pid) || pid.length > 100)
    ) {
      setError("Provider ID 不能包含空白或控制字符，最多 100 个字符。");
      return;
    }
    // 后端会把「ID 命中内置表」的草稿当成第三方；自定义不能用这些 ID。
    if (!editing && pid && (catalog ?? []).some((e) => e.id === pid)) {
      setError("这个 Provider ID 是内置服务商用的，换一个。");
      return;
    }
    // 已有服务商同 id：后端也会拒绝，这里先拦一道。
    if (!editing && pid && endpoints.some((e) => e.id === pid)) {
      setError("这个 Provider ID 已经用过了，换一个。");
      return;
    }
    const modelError = validateProviderModels(models);
    if (modelError) {
      setError(modelError);
      return;
    }
    setSaving(true);
    setError(null);
    try {
      const ep = await api.saveProvider({
        // 编辑一律用原 ID；新建时留空由后端生成。
        id: initial?.id ?? (editing ? null : pid || null),
        catalogId: null,
        editing,
        kind: "custom",
        name,
        baseUrl,
        protocol,
        apiKey: apiKey.trim() ? apiKey.trim() : initial ? null : "",
        models: normalizedModels(models),
      });
      onSaved(ep);
    } catch (e) {
      setError(errText(e));
    } finally {
      setSaving(false);
    }
  }

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {/* 和第三方服务商表单一样：内容框封顶后框内滚动，取消/创建服务商在框外。 */}
      <div className="min-h-0 overflow-y-auto">
        <div className="space-y-4 p-5">
          <div className="text-[11px] leading-relaxed text-muted">
            连接中转站、自部署服务或其他兼容 OpenAI / Anthropic
            协议的接口，需填写 API 地址、协议和模型。
          </div>

          <Field label="Provider ID">
            {editing ? (
              <span className="selectable text-[12px] text-muted">
                {initial?.id}
              </span>
            ) : (
              <input
                value={providerId}
                onChange={(e) => setProviderId(e.target.value)}
                placeholder="acme-gateway"
                className="w-full bg-transparent outline-none placeholder:text-muted/70"
              />
            )}
          </Field>
          <div className="-mt-3 text-[11px] leading-relaxed text-muted">
            在请求中唯一标识该服务商，并用于派生凭据名。留空自动生成。
          </div>

          <Field label="显示名称">
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="显示名称"
              className="w-full bg-transparent outline-none placeholder:text-muted/70"
            />
          </Field>

          <Field label="API 地址">
            <input
              value={baseUrl}
              onChange={(e) => setBaseUrl(e.target.value)}
              placeholder="https://gateway.example/v1"
              className="w-full bg-transparent outline-none placeholder:text-muted/70"
            />
          </Field>

          <label className="block">
            <div className="mb-1.5 text-[12px] text-muted">API 协议</div>
            <select
              value={protocol}
              onChange={(e) => setProtocol(e.target.value as Protocol)}
              className="w-full cursor-pointer rounded border border-line bg-panel px-2 py-1.5 text-[12px] text-ink outline-none focus:border-accent"
            >
              <option value="openai">OpenAI Chat Completions</option>
              <option value="openai-responses">OpenAI Responses</option>
              <option value="anthropic">Anthropic Messages</option>
              <option value="ollama">Ollama 原生</option>
            </select>
          </label>

          <ApiKeyField
            value={apiKey}
            onChange={setApiKey}
            stored={initial?.hasApiKey ?? false}
            addressChanged={addressChanged}
          />

          <div className="border-t border-line/50 pt-3">
            <ModelDirectory
              models={models}
              onChange={setModels}
              onFetch={baseUrl.trim() ? () => setFetchOpen(true) : undefined}
              onRestore={() => {
                setModels([]);
                setError(null);
              }}
            />
          </div>
        </div>
      </div>

      {error && (
        <div className="shrink-0 px-5 pt-3">
          <FormError text={error} />
        </div>
      )}

      <FormFooter
        saving={saving}
        primaryLabel={editing ? "保存" : "创建服务商"}
        onCancel={onCancel}
        onSave={() => void doSave()}
      />

      {fetchOpen && (
        <FetchModelsDialog
          source={{
            kind: "remote",
            baseUrl: baseUrl.trim(),
            protocol,
            apiKey,
            endpointId: initial?.id ?? null,
            usesStoredKey:
              editing && !apiKey.trim() && (initial?.hasApiKey ?? false),
          }}
          existing={models}
          onClose={() => setFetchOpen(false)}
          onAdd={(added) => setModels((list) => [...list, ...added])}
        />
      )}
    </div>
  );
}

/** ID / 显示名可改，展开后设上下文窗口和最大输出。 */
function ModelDirectory({
  models,
  onChange,
  onFetch,
  onRestore,
}: {
  models: ProviderModel[];
  onChange: (models: ProviderModel[]) => void;
  /** 有值时显示「获取可用模型」；编辑自定义服务商时也会传。 */
  onFetch?: () => void;
  /** 有值时显示「恢复默认」；模型目录为空时不显示。 */
  onRestore?: () => void;
}) {
  const [expanded, setExpanded] = useState<Set<number>>(new Set());
  const [restoreArmed, setRestoreArmed] = useState(false);

  // 「恢复默认」要确认一次；几秒没点就当放弃。
  useEffect(() => {
    if (!restoreArmed) return;
    const timer = setTimeout(() => setRestoreArmed(false), 4000);
    return () => clearTimeout(timer);
  }, [restoreArmed]);

  useEffect(() => {
    if (models.length === 0) setRestoreArmed(false);
  }, [models.length]);

  const duplicateIds = new Set<string>();
  {
    const seen = new Set<string>();
    for (const m of models) {
      const id = m.id.trim();
      if (id && seen.has(id)) duplicateIds.add(id);
      seen.add(id);
    }
  }

  function patch(index: number, next: Partial<ProviderModel>) {
    onChange(models.map((m, i) => (i === index ? { ...m, ...next } : m)));
  }

  function toggle(index: number) {
    setExpanded((set) => {
      const next = new Set(set);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });
  }

  function add() {
    onChange([
      ...models,
      { id: "", name: "", contextWindow: 0, maxTokens: 0 },
    ]);
    setExpanded((set) => new Set(set).add(models.length));
  }

  return (
    <div>
      <div className="flex items-center gap-2">
        <span className="text-[12px] font-medium">模型目录</span>
        <div className="min-w-4 flex-1" />
        {onRestore && models.length > 0 && (
          <button
            onClick={() => {
              if (restoreArmed) {
                setRestoreArmed(false);
                setExpanded(new Set());
                onRestore();
              } else {
                setRestoreArmed(true);
              }
            }}
            className={`shrink-0 cursor-pointer rounded border px-2 py-[3px] text-[11px] leading-none ${
              restoreArmed
                ? "border-danger/60 text-danger"
                : "border-line hover:border-accent hover:text-accent"
            }`}
          >
            {restoreArmed ? "确认恢复默认？" : "恢复默认"}
          </button>
        )}
        {onFetch && (
          <button
            onClick={onFetch}
            className="shrink-0 cursor-pointer text-[11px] text-muted hover:text-accent"
          >
            获取可用模型
          </button>
        )}
      </div>
      <div className="mt-2.5">
        {models.length === 0 ? (
          <div className="rounded border border-dashed border-line px-3 py-4 text-center text-[12px] leading-relaxed text-muted">
            模型选择器中将不显示任何模型；目录外 ID 仍可直接发送。
          </div>
        ) : (
          <div className="space-y-1.5">
            {models.map((m, i) => {
              const id = m.id.trim();
              const dup = id !== "" && duplicateIds.has(id);
              const open = expanded.has(i);
              return (
                <div
                  key={i}
                  className={`rounded bg-panel ${
                    dup ? "border border-danger/50" : ""
                  }`}
                >
                  <div className="flex items-center gap-1.5">
                    <input
                      value={m.id}
                      onChange={(e) => patch(i, { id: e.target.value })}
                      placeholder="模型 ID"
                      className={`min-w-0 flex-1 rounded border bg-canvas px-2.5 py-1.5 text-[12px] outline-none placeholder:text-muted/70 focus:border-accent ${
                        dup ? "border-danger/60" : "border-line/60"
                      }`}
                    />
                    <input
                      value={m.name}
                      onChange={(e) => patch(i, { name: e.target.value })}
                      placeholder="显示名称"
                      className="min-w-0 flex-1 rounded border border-line/60 bg-canvas px-2.5 py-1.5 text-[12px] outline-none placeholder:text-muted/70 focus:border-accent"
                    />
                    <button
                      onClick={() => toggle(i)}
                      className="flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded text-muted hover:bg-hover hover:text-ink"
                      data-tip={open ? "收起窗口设置" : "设置上下文窗口 / 最大输出"}
                      aria-label={open ? "收起窗口设置" : "展开窗口设置"}
                    >
                      <ChevronRight
                        className={`h-3.5 w-3.5 transition-transform ${
                          open ? "rotate-90" : ""
                        }`}
                      />
                    </button>
                    <button
                      onClick={() =>
                        onChange(models.filter((_, j) => j !== i))
                      }
                      className="shrink-0 cursor-pointer px-1 text-[11px] text-muted hover:text-danger"
                      aria-label="删除模型"
                    >
                      <TrashIcon className="h-3.5 w-3.5" />
                    </button>
                  </div>
                  {open && (
                    <div className="grid grid-cols-2 gap-2 border-t border-line/50 px-2.5 py-2">
                      <label className="block">
                        <div className="mb-1 text-[11px] text-muted">
                          上下文窗口（tokens）
                        </div>
                        <input
                          inputMode="numeric"
                          value={m.contextWindow ? String(m.contextWindow) : ""}
                          onChange={(e) => {
                            const n = parseTokenCount(e.target.value);
                            if (n !== null) patch(i, { contextWindow: n });
                          }}
                          placeholder="未设置"
                          className="w-full rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/70 focus:border-accent"
                        />
                      </label>
                      <label className="block">
                        <div className="mb-1 text-[11px] text-muted">
                          最大输出（tokens）
                        </div>
                        <input
                          inputMode="numeric"
                          value={m.maxTokens ? String(m.maxTokens) : ""}
                          onChange={(e) => {
                            const n = parseTokenCount(e.target.value);
                            if (n !== null) patch(i, { maxTokens: n });
                          }}
                          placeholder="留空按协议默认"
                          className="w-full rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/70 focus:border-accent"
                        />
                      </label>
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </div>

      <div className="mt-2">
        <button
          onClick={add}
          className="cursor-pointer rounded border border-line bg-canvas px-3 py-1.5 text-[12px] hover:border-accent hover:text-accent"
        >
          + 添加模型
        </button>
      </div>
    </div>
  );
}

/**
 * 仅用于界面提示的地址比较，规则和后端 `provider::normalize_base` 保持一致。
 * 两边逻辑如果以后调整，这里也要跟着改；它不参与保存，真正的清 Key 判断在
 * `model_config::save_provider`。
 */
function comparableBaseUrl(raw: string): string {
  const b = raw.trim().replace(/\/+$/, "");
  for (const tail of [
    "/v1/chat/completions",
    "/chat/completions",
    "/v1/responses",
    "/responses",
    "/v1/messages/count_tokens",
    "/v1/messages",
    "/messages",
    "/v1/models",
    "/models",
    "/api/chat",
    "/api/tags",
  ]) {
    if (b.endsWith(tail)) {
      return b.slice(0, -tail.length).replace(/\/+$/, "");
    }
  }
  return b;
}

/**
 * 两个地址是不是同一个服务：在 `comparableBaseUrl` 的基础上，再把回环地址的
 * 写法（`localhost` / `127.0.0.1` / `[::1]`）统一掉、忽略大小写和末尾斜杠。
 * 向量模型按地址去服务商目录里反查显示名时用。
 */
function sameServiceAddress(a: string, b: string): boolean {
  const canon = (raw: string) =>
    comparableBaseUrl(raw)
      .toLowerCase()
      .replace(/\/\/(localhost|\[::1\])(?=[:/]|$)/, "//127.0.0.1")
      .replace(/\/+$/, "");
  return canon(a) === canon(b);
}

function ApiKeyField({
  value,
  onChange,
  stored,
  addressChanged = false,
}: {
  value: string;
  onChange: (value: string) => void;
  /** 库里已经有 Key：留空表示不改。 */
  stored: boolean;
  /** 地址改过：留空保存会清掉已存 Key。 */
  addressChanged?: boolean;
}) {
  const clearsStoredKey = stored && addressChanged && !value.trim();
  // 明文显示 Key 的状态。只在本次编辑期间有效，切走就回到隐藏——不做持久化，
  // 免得下次打开设置时上一个人的 Key 就那么大喇喇地摊在屏幕上。
  const [visible, setVisible] = useState(false);
  return (
    <>
      <Field label="API 密钥">
        <div className="flex items-center gap-2">
          <input
            type={visible ? "text" : "password"}
            value={value}
            onChange={(e) => onChange(e.target.value)}
            placeholder={
              stored
                ? addressChanged
                  ? "已保存，留空保存会清除"
                  : "已保存，留空则不改"
                : "输入 API 密钥"
            }
            className="w-full bg-transparent outline-none placeholder:text-muted/70"
          />
          {/* 自己画一个常驻的显示/隐藏钮。
              WebView2 对 type=password 会塞一个原生的「小眼睛」，但它只在输入框
              有焦点（或悬停）时出现，鼠标一移开就没了，看着像按钮消失。
              原生那个已经在 index.css 里关掉，这里用我们自己的，样子和位置都稳定。 */}
          <button
            type="button"
            onClick={() => setVisible((v) => !v)}
            disabled={!value}
            data-tip={
              value
                ? visible
                  ? "隐藏 Key"
                  : "显示 Key"
                : stored
                  ? "已存的 Key 不回显；要换就直接填新的"
                  : "先填 Key"
            }
            className="shrink-0 cursor-pointer rounded px-1.5 py-0.5 text-[11px] text-muted hover:text-ink disabled:cursor-default disabled:opacity-40"
          >
            {visible ? "隐藏" : "显示"}
          </button>
        </div>
      </Field>
      {clearsStoredKey && (
        <div className="-mt-3 text-[11px] leading-relaxed text-muted">
          API 地址已修改；Key 留空保存会清除已保存的那把。
        </div>
      )}
    </>
  );
}

function FormError({ text }: { text: string }) {
  return (
    <div className="selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
      {text}
    </div>
  );
}

function FormFooter({
  saving,
  primaryLabel,
  onCancel,
  onSave,
}: {
  saving: boolean;
  primaryLabel: string;
  onCancel: () => void;
  onSave: () => void;
}) {
  // 底条在表单滚动框外面（参照技能编辑器）：内容多时表单框自己滚，按钮不
  // 会被盖住也不随滚动移动；内容不够高时表单框按内容收缩，按钮紧跟着它。
  return (
    <div className="flex shrink-0 items-center justify-end gap-2 border-t border-line/60 px-5 py-3">
      <button
        onClick={onCancel}
        className="cursor-pointer rounded border border-line px-3 py-1.5 text-[12px] hover:bg-panel"
      >
        取消
      </button>
      <button
        onClick={onSave}
        disabled={saving}
        className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
      >
        {saving ? "保存中…" : primaryLabel}
      </button>
    </div>
  );
}

/**
 * 「获取可用模型」弹窗：只往目录里补新 ID，不动已有的编辑。
 *
 * 第三方服务商的清单直接来自随包维护配置（`list_provider_catalog` 已经随表单
 * 一起读进来了），不联网、也不要 Key；自定义模型 API 按表单里的地址和 Key
 * 去接口拉一次。编辑自定义服务商且没填新 Key 时，后端会复用已存 Key（仅当
 * 地址没改）。
 */
type FetchSource =
  | { kind: "catalog"; providerName: string; models: ProviderModel[] }
  | {
      kind: "remote";
      baseUrl: string;
      protocol: Protocol;
      apiKey: string;
      endpointId: string | null;
      usesStoredKey: boolean;
    };

function FetchModelsDialog({
  source,
  existing,
  onClose,
  onAdd,
}: {
  source: FetchSource;
  existing: ProviderModel[];
  onClose: () => void;
  onAdd: (added: ProviderModel[]) => void;
}) {
  const fromCatalog = source.kind === "catalog";
  const [fetching, setFetching] = useState(!fromCatalog);
  const [fetched, setFetched] = useState<ProviderModel[]>(
    fromCatalog ? source.models : [],
  );
  const [selected, setSelected] = useState<Set<string>>(
    new Set(
      (fromCatalog ? source.models : [])
        .filter((m) => !existing.some((e) => e.id === m.id))
        .map((m) => m.id),
    ),
  );
  const [query, setQuery] = useState("");
  const [error, setError] = useState<string | null>(null);

  const existingIds = new Set(existing.map((m) => m.id));

  useEffect(() => {
    if (source.kind === "catalog") return;
    let alive = true;
    api
      .fetchProviderModels({
        baseUrl: source.baseUrl,
        protocol: source.protocol,
        // 表单里填了新 Key 就优先用新的；留空时才让后端按 endpointId
        // 决定是否复用已存 Key（地址改过会被后端拒绝）。
        apiKey: source.apiKey.trim() || null,
        endpointId: source.endpointId,
      })
      .then((list) => {
        if (!alive) return;
        setFetched(list);
        setSelected(
          new Set(list.filter((m) => !existingIds.has(m.id)).map((m) => m.id)),
        );
      })
      .catch((e) => {
        if (alive) setError(errText(e));
      })
      .finally(() => {
        if (alive) setFetching(false);
      });
    return () => {
      alive = false;
    };
    // 弹窗每次打开都是新挂载，按一次请求处理。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  const newSelected = fetched.filter(
    (m) => selected.has(m.id) && !existingIds.has(m.id),
  ).length;
  const visible = fetched.filter((m) => matches(m, query));

  return createPortal(
    <div
      className="dialog-backdrop fixed inset-0 z-[60] flex items-center justify-center p-8"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="dialog-card flex max-h-[480px] w-[520px] max-w-full flex-col rounded-xl border border-line bg-canvas p-4 shadow-2xl">
        <div className="flex shrink-0 items-center justify-between">
          <div className="text-[13px] font-medium">获取可用模型</div>
          <button
            onClick={onClose}
            className="flex h-6 w-6 cursor-pointer items-center justify-center rounded text-ink hover:bg-hover"
            aria-label="关闭"
          >
            <XIcon className="h-3.5 w-3.5" />
          </button>
        </div>
        <div className="mt-1 shrink-0 truncate text-[11px] text-muted">
          {source.kind === "catalog"
            ? `从内置目录读取「${source.providerName}」的模型清单，只会添加目录里还没有的模型。`
            : `从 ${source.baseUrl} 拉取，只会添加目录里还没有的模型。${
                source.usesStoredKey ? "API Key 使用已保存的那把（地址未改时）。" : ""
              }`}
        </div>

        {fetching ? (
          <div className="py-10 text-center text-[12px] text-muted">
            正在请求服务商…
          </div>
        ) : error ? (
          <div className="mt-3 selectable whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[12px] text-danger">
            {error}
          </div>
        ) : (
          <>
            <div className="mt-3 flex shrink-0 items-center gap-2">
              <input
                autoFocus
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                placeholder="搜索模型 ID 或名称"
                className="min-w-0 flex-1 rounded border border-line bg-panel px-2.5 py-1.5 text-[12px] outline-none placeholder:text-muted/70 focus:border-accent"
              />
              <button
                onClick={() =>
                  setSelected(
                    new Set(
                      fetched
                        .filter(
                          (m) =>
                            !existingIds.has(m.id) && matches(m, query),
                        )
                        .map((m) => m.id),
                    ),
                  )
                }
                className="shrink-0 cursor-pointer text-[11px] text-muted hover:text-ink"
              >
                全选
              </button>
              <button
                onClick={() => setSelected(new Set())}
                className="shrink-0 cursor-pointer text-[11px] text-muted hover:text-ink"
              >
                取消全选
              </button>
            </div>

            <div className="mt-2 min-h-0 flex-1 overflow-y-auto rounded border border-line/60 bg-panel p-1">
              {fetched.length === 0 ? (
                <div className="px-2 py-6 text-center text-[12px] text-muted">
                  {fromCatalog
                    ? "内置目录里还没有这个服务商的模型。"
                    : "服务商没有返回任何模型。"}
                </div>
              ) : (
                visible.map((m) => {
                  const exists = existingIds.has(m.id);
                  return (
                    <label
                      key={m.id}
                      className={`flex items-center gap-2 rounded px-2 py-1.5 text-[12px] hover:bg-hover ${
                        exists ? "cursor-default opacity-60" : "cursor-pointer"
                      }`}
                    >
                      <input
                        type="checkbox"
                        disabled={exists}
                        checked={exists || selected.has(m.id)}
                        onChange={(e) => {
                          setSelected((set) => {
                            const next = new Set(set);
                            if (e.target.checked) next.add(m.id);
                            else next.delete(m.id);
                            return next;
                          });
                        }}
                      />
                      <span className="min-w-0 flex-1 truncate">
                        {m.id}
                        {m.name && m.name !== m.id && (
                          <span className="ml-1.5 text-muted">{m.name}</span>
                        )}
                      </span>
                      {exists && (
                        <span className="shrink-0 text-[11px] text-muted">
                          已在目录
                        </span>
                      )}
                    </label>
                  );
                })
              )}
            </div>

            <div className="mt-3 flex shrink-0 items-center justify-between border-t border-line/60 pt-3">
              <span className="text-[11px] text-muted">已选 {newSelected} 个</span>
              <div className="flex gap-2">
                <button
                  onClick={onClose}
                  className="cursor-pointer rounded border border-line px-3 py-1.5 text-[12px] hover:bg-panel"
                >
                  取消
                </button>
                <button
                  onClick={() => {
                    onAdd(
                      fetched.filter(
                        (m) => selected.has(m.id) && !existingIds.has(m.id),
                      ),
                    );
                    onClose();
                  }}
                  disabled={newSelected === 0}
                  className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
                >
                  添加到目录
                </button>
              </div>
            </div>
          </>
        )}
      </div>
    </div>,
    document.body,
  );
}

/** 只收十进制整数；空串是合法的中间态（= 0 / 按默认）。 */
function parseTokenCount(value: string): number | null {
  const text = value.trim();
  if (text === "") return 0;
  if (!/^\d+$/.test(text)) return null;
  const n = Number(text);
  return Number.isSafeInteger(n) ? n : null;
}

function validateProviderModels(models: ProviderModel[]): string | null {
  const seen = new Set<string>();
  for (const m of models) {
    const id = m.id.trim();
    if (!id) return "模型的 ID 不能为空。";
    if (seen.has(id)) return `模型 ID 重复：${id}`;
    seen.add(id);
    if (m.contextWindow > 2_000_000) {
      return `模型「${id}」的上下文窗口最多 2000000。`;
    }
    if (m.maxTokens > 1_000_000) {
      return `模型「${id}」的最大输出最多 1000000。`;
    }
  }
  return null;
}

function normalizedModels(models: ProviderModel[]): ProviderModel[] {
  return models.map((m) => ({
    id: m.id.trim(),
    name: m.name.trim(),
    contextWindow: m.contextWindow,
    maxTokens: m.maxTokens,
  }));
}

function matches(m: ProviderModel, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return (
    m.id.toLowerCase().includes(q) || m.name.toLowerCase().includes(q)
  );
}

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <label className="block">
      <div className="mb-1 text-[11px] text-muted">{label}</div>
      <div className="rounded border border-line bg-panel px-2.5 py-1.5 focus-within:border-accent">
        {children}
      </div>
    </label>
  );
}
