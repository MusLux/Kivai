import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { api, errText } from "../lib/ipc";
import { ChevronDown, ChevronRight } from "./icons";
import { PopMenuLabel } from "./PopMenu";
import type { Endpoint, EndpointKind, ModelInfo, ModelKind, Protocol } from "../types";

/** 服务商类型在界面上的叫法。老值（local/cloud）不再画徽章，返回 null。 */
function kindLabel(kind: EndpointKind): string | null {
  switch (kind) {
    case "third_party":
      return "第三方";
    case "custom":
      return "自定义";
    case "builtin":
      return "内置";
    case "local":
    case "cloud":
      return null;
  }
}

/** 模型目录 → 选择器用的形状。显示名放进 `label`，空名时退回模型 ID。 */
function directoryModels(ep: Endpoint): ModelInfo[] {
  return ep.models.map((m) => ({
    id: m.id,
    size: null,
    family: null,
    kind: "unknown" as const,
    label: m.name.trim() || m.id,
  }));
}

/**
 * 实时列表（`/v1/models`）只有模型 ID；该服务商的目录里配过同名模型时，
 * 把目录里的显示名套上去。媒体/语音选择器走这条路，这样列表也显示显示名。
 */
function applyDirectoryNames(ep: Endpoint, list: ModelInfo[]): ModelInfo[] {
  if (ep.models.length === 0) return list;
  const names = new Map(ep.models.map((m) => [m.id, m.name.trim()]));
  return list.map((m) => {
    const name = names.get(m.id);
    return name ? { ...m, label: name } : m;
  });
}

function fmtSize(bytes: number | null): string {
  if (bytes == null) return "";
  const gb = bytes / 1024 ** 3;
  if (gb >= 1) return `${gb.toFixed(1)}GB`;
  return `${(bytes / 1024 ** 2).toFixed(0)}MB`;
}

const KIND_LABEL: Record<ModelKind, string> = {
  text: "文本",
  image: "图像",
  video: "视频",
  audio: "语音识别",
  speech: "配音",
  unknown: "未分类",
};

/**
 * 适配器（兼容协议）在界面上的叫法，和 Rust 侧 `Protocol` 一一对应。
 *
 * 这一层会说人话，不直接把 `openai` 这种内部值端给用户：本地/云端回答的是
 * 「跑在哪」，它回答的是「按哪套协议说话」，两件事都要能一眼看出来。
 */
const PROTOCOL_LABEL: Record<Protocol, string> = {
  openai: "OpenAI 兼容",
  ollama: "Ollama",
  anthropic: "Anthropic",
  "openai-responses": "OpenAI Responses",
};

function kindsLabel(kinds: ModelKind[]): string {
  return kinds.length > 0 ? kinds.map((k) => KIND_LABEL[k]).join("/") : "指定类型";
}

/** 弹层的视口坐标。`top`/`bottom` 二选一：下面放不下时改成贴着按钮上沿。 */
interface PopPos {
  left: number;
  width: number;
  maxHeight: number;
  top?: number;
  bottom?: number;
}

/**
 * 「AI模型」里的模型下拉框。
 *
 * 交互：点开 → 列出所有接入点 → 点某个接入点才去拉它的模型列表（懒加载）。
 * 懒加载是有意的：本地有十几个模型时，一上来就全部拉一遍会卡顿，
 * 而且用户多半只想用其中一个。
 *
 * 展开之后**列表长到一定规模会自动出现搜索框**（见 ModelList）。
 * 这条不是锦上添花：云端服务商的模型目录动辄两三百个（硅基流动就是），
 * 靠滚动找一个 `Qwen/Qwen2.5-7B-Instruct` 基本等于大海捞针，
 * 而「在这个下拉框里翻不到想要的模型」跟「这个模型不能用」在体感上是一回事。
 *
 * 弹层挂在 `document.body` 上（portal + fixed），不是按钮旁边的 absolute。
 * 设置窗口的内容区自己是 `overflow-y-auto`，absolute 弹层会被它裁掉——
 * 下拉框展开后看不见，得滚动窗口右边缘才露出来。portal 之后弹层脱离那个
 * 裁剪容器；位置跟着按钮的 `getBoundingClientRect()` 算，空间不够时向上翻。
 */
export function ModelPicker({
  endpoints,
  activeEndpointId,
  activeModel,
  emptyLabel = "未配置模型",
  align = "left",
  compact = false,
  openNonce = 0,
  disabled,
  protocols,
  kinds,
  excludeKinds,
  allowManual,
  allowShowAll,
  /**
   * 用服务商的模型目录（`models.yml`）而不是实时拉 `/v1/models`。
   * 会话、提炼、子 Agent、技能评审这些**聊天**选择器都走目录；媒体/语音
   * 继续实时拉，因为它们要按模态过滤，目录里没有模态信息。
   */
  useDirectory,
  onPick,
}: {
  endpoints: Endpoint[];
  activeEndpointId: string | null;
  activeModel: string | null;
  /** 还没选时按钮上写什么。设置里的提炼模型是可选的，不选也是一种状态。 */
  emptyLabel?: string;
  /** 弹层朝哪边展开。设置面板里靠左（右边没有那么多地方）。 */
  align?: "left" | "right";
  /**
   * 输入框旁那一版：只写模型名，不写接入点名、不铺「本地/云端」徽章。
   * 2026-12-02 用户定：这一处空间紧，模型名才是要一眼看见的；
   * 接入点、完整地址和协议都放 tooltip 里。
   */
  compact?: boolean;
  /** 值变化时自动展开。给 `/model` 这种没有按钮可点的入口用。 */
  openNonce?: number;
  disabled: boolean;
  /** 只列这些协议的接入点。媒体选择器不传它，由调用方先排掉 Ollama。 */
  protocols?: Protocol[];
  /** 只列这些类型的模型（图像/视频/配音/语音识别选择器）。 */
  kinds?: ModelKind[];
  /** 不列这些类型的模型（提炼选择器）。对话选择器不过滤，任何类型都能选。 */
  excludeKinds?: ModelKind[];
  /**
   * 允许手动填模型名（语音选择器）。很多服务商的 `/v1/models` 根本不列 ASR
   * 模型，只靠列表就永远选不到 whisper。填列表里没有的名字按「未验证」保存。
   */
  allowManual?: boolean;
  /**
   * 是否给「显示全部」这个口子。默认给（图像/视频）；语音识别/配音**不给**——必须是
   * 过滤后的，不能让用户一键把对话模型选进语音槽位。
   */
  allowShowAll?: boolean;
  useDirectory?: boolean;
  /** `verified` 只对语音有意义：`false` = 手动填的、不在列表里。 */
  onPick: (endpointId: string, model: string, verified?: boolean) => void;
}) {
  const [open, setOpen] = useState(false);
  const [expanded, setExpanded] = useState<string | null>(null);
  const [models, setModels] = useState<Record<string, ModelInfo[]>>({});
  const [loading, setLoading] = useState<string | null>(null);
  /**
   * 错误按接入点分开存，不能共用一个字符串。
   *
   * 共用的时候，先点的接入点晚一步报错，会显示在后点的接入点下面——用户
   * 明明已经看见模型列表了，下面还挂着一句「连接不上」，像是这一段加载失败了。
   * 报错只能跟着它自己的接入点走。
   */
  const [errors, setErrors] = useState<Record<string, string>>({});
  /** 每个接入点最近一次请求的序号：晚到的旧响应直接丢掉，不覆盖新结果。 */
  const requestSeq = useRef<Record<string, number>>({});
  const boxRef = useRef<HTMLDivElement>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<PopPos | null>(null);
  /** 上一次处理过的 `openNonce`：只有它变了才展开，普通重渲染不重开。 */
  const lastOpenNonce = useRef(openNonce);

  useEffect(() => {
    if (openNonce !== lastOpenNonce.current) {
      lastOpenNonce.current = openNonce;
      setOpen(true);
    }
  }, [openNonce]);

  const updatePosition = useCallback(() => {
    const btn = btnRef.current;
    if (!btn) return;
    const rect = btn.getBoundingClientRect();
    const margin = 8;
    const gap = 4;
    const width = Math.min(320, window.innerWidth - margin * 2);
    // 左右先按 `align` 对齐按钮，再夹回视口内（设置窗口可以拖得很窄）。
    const left = Math.min(
      Math.max(align === "left" ? rect.left : rect.right - width, margin),
      Math.max(margin, window.innerWidth - width - margin),
    );
    const below = window.innerHeight - rect.bottom - gap - margin;
    const above = rect.top - gap - margin;
    // 下面放不下、上面更宽裕时才往上翻；否则保持向下，只是矮一点。
    const flip = below < 180 && above > below;
    const maxHeight = Math.max(120, Math.min(flip ? above : below, window.innerHeight * 0.6));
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
  }, [align]);

  // 打开时量一次按钮位置；设置窗口内容区滚动、窗口缩放时跟着重新量，
  // 弹层才不会和按钮脱开。`capture` 是必须的——那个滚动容器不是 window。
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
      // 弹层在 portal 里，不在 boxRef 的子树里；不单独判它的话，
      // 点弹层里的滚动条/按钮会先被当成「点外面」关掉。
      if (!boxRef.current?.contains(target) && !popRef.current?.contains(target)) {
        setOpen(false);
      }
    }
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  const visibleEndpoints = protocols
    ? endpoints.filter((e) => protocols.includes(e.protocol))
    : endpoints;
  const active = endpoints.find((e) => e.id === activeEndpointId) ?? null;
  // 目录里填了显示名就显示它；没填、或这个选择器走实时 `/v1/models` 时退回 ID。
  const activeModelLabel = active
    ? (active.models.find((m) => m.id === activeModel)?.name.trim() || activeModel)
    : activeModel;
  const label = active
    ? `${activeModelLabel ?? "选模型"} · ${active.label}`
    : emptyLabel;

  async function toggleEndpoint(ep: Endpoint) {
    if (expanded === ep.id) {
      setExpanded(null);
      return;
    }
    setExpanded(ep.id);
    // 重新展开就清掉这个接入点上一次的错误；别的接入点的错误不动。
    setErrors((prev) => {
      if (!(ep.id in prev)) return prev;
      const next = { ...prev };
      delete next[ep.id];
      return next;
    });
    // 目录是本地的，不用请求。
    if (useDirectory || models[ep.id]) return;

    // 同一个接入点连续点开/收起可能让两个请求同时在飞。只认最后一个：
    // 旧请求晚到的成功会覆盖新结果，晚到的失败更会在模型已经显示之后
    // 又冒出一句「连接不上」。
    const seq = (requestSeq.current[ep.id] ?? 0) + 1;
    requestSeq.current[ep.id] = seq;
    setLoading(ep.id);
    try {
      const list = await api.listModels(ep.id);
      if (requestSeq.current[ep.id] !== seq) return;
      setModels((m) => ({ ...m, [ep.id]: list }));
    } catch (e) {
      if (requestSeq.current[ep.id] !== seq) return;
      setErrors((prev) => ({ ...prev, [ep.id]: errText(e) }));
    } finally {
      // 只清自己那一条：另一个接入点可能正显示「读取中…」。
      if (requestSeq.current[ep.id] === seq) {
        setLoading((cur) => (cur === ep.id ? null : cur));
      }
    }
  }

  return (
    <div className="relative" ref={boxRef}>
      <button
        ref={btnRef}
        disabled={disabled}
        onClick={() => setOpen((o) => !o)}
        className={
          compact
            ? "flex max-w-[260px] cursor-pointer items-center gap-1 rounded px-1.5 py-1 text-[12px] text-muted transition-colors hover:bg-hover hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
            : "flex max-w-[340px] cursor-pointer items-center gap-2 rounded border border-line px-2.5 py-1 text-[13px] hover:border-accent disabled:cursor-not-allowed disabled:opacity-50"
        }
        data-tip={
          active
            ? compact
              ? `当前会话 · ${active.label} · ${active.baseUrl}（${PROTOCOL_LABEL[active.protocol]}）· 下一轮生效`
              : `${active.baseUrl}（${PROTOCOL_LABEL[active.protocol]}）`
            : "还没有配置模型"
        }
      >
        {compact ? (
          <>
            <span className="truncate">
              {active ? (activeModelLabel ?? "选模型") : emptyLabel}
            </span>
            <ChevronDown className="h-3 w-3 shrink-0 text-muted" />
          </>
        ) : (
          <>
            <span className="truncate">{label}</span>
            {active && (
              <>
                <span className="shrink-0 text-[11px] text-muted">
                  {PROTOCOL_LABEL[active.protocol]}
                </span>
                {kindLabel(active.kind) && (
                  <span className="shrink-0 rounded bg-accent-soft px-1.5 text-[11px] text-accent">
                    {kindLabel(active.kind)}
                  </span>
                )}
              </>
            )}
            <ChevronDown className="h-3 w-3 shrink-0 text-muted" />
          </>
        )}
      </button>

      {open &&
        pos &&
        createPortal(
          <div
            ref={popRef}
            className="menu-pop fixed z-50 overflow-y-auto rounded-md border border-line bg-panel shadow-xl"
            style={{
              left: pos.left,
              top: pos.top,
              bottom: pos.bottom,
              width: pos.width,
              maxHeight: pos.maxHeight,
            }}
          >
          {/* 输入框旁这一版和推理等级浮层保持一致：打开后最上面一行是控件名。
              设置页里的选择器不加，那里本身就有字段标题。 */}
          {compact && <PopMenuLabel>模型选择</PopMenuLabel>}
          {visibleEndpoints.length === 0 ? (
            <div className="p-3 text-[13px] leading-relaxed text-muted">
              {endpoints.length === 0
                ? compact
                  ? "还没有配置任何模型服务商。先在「设置 → 模型」添加一个。"
                  : "还没有配置任何模型服务商。点上面的「添加模型服务商」配一个。"
                : "没有符合要求的模型服务商。"}
            </div>
          ) : (
            visibleEndpoints.map((ep) => (
              <div key={ep.id} className="border-b border-line/60 last:border-0">
                <button
                  onClick={() => toggleEndpoint(ep)}
                  className="flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-left hover:bg-accent-soft/40"
                >
                  {expanded === ep.id ? (
                    <ChevronDown className="h-3 w-3 shrink-0 text-muted" />
                  ) : (
                    <ChevronRight className="h-3 w-3 shrink-0 text-muted" />
                  )}
                  <span className="min-w-0 flex-1 truncate text-[13px]">{ep.label}</span>
                  <span className="shrink-0 text-[11px] text-muted">
                    {PROTOCOL_LABEL[ep.protocol]}
                  </span>
                  {kindLabel(ep.kind) && (
                    <span className="shrink-0 rounded bg-accent-soft px-1.5 text-[11px] text-accent">
                      {kindLabel(ep.kind)}
                    </span>
                  )}
                </button>

                {expanded === ep.id && (
                  <div className="pb-1">
                    {!useDirectory && loading === ep.id && (
                      <div className="px-3 py-1.5 text-[12px] text-muted">读取中…</div>
                    )}
                    {!useDirectory && errors[ep.id] && (
                      <div className="selectable px-3 py-1.5 text-[12px] text-danger">
                        {errors[ep.id]}
                      </div>
                    )}
                    {!useDirectory && loading !== ep.id && !errors[ep.id] &&
                      (models[ep.id]?.length ?? 0) === 0 && (
                        <div className="px-3 py-1.5 text-[12px] text-muted">
                          这个地址下没有可用的模型
                        </div>
                      )}
                    {useDirectory && ep.models.length === 0 && (
                      <div className="px-3 py-1.5 text-[12px] leading-relaxed text-muted">
                        这个服务商还没有模型。去「设置 → 模型」里编辑它，添加模型。
                      </div>
                    )}
                    {((useDirectory && ep.models.length > 0) ||
                      (!useDirectory && loading !== ep.id && (models[ep.id]?.length ?? 0) > 0)) && (
                      <ModelList
                        list={
                          useDirectory
                            ? directoryModels(ep)
                            : applyDirectoryNames(ep, models[ep.id]!)
                        }
                        kinds={kinds}
                        excludeKinds={excludeKinds}
                        allowShowAll={allowShowAll}
                        selectedId={ep.id === activeEndpointId ? activeModel : null}
                        onPick={(model, verified) => {
                          onPick(ep.id, model, verified);
                          setOpen(false);
                        }}
                      />
                    )}
                    {allowManual && !useDirectory && loading !== ep.id && (
                      <ManualModel
                        list={models[ep.id]}
                        kinds={kinds ?? ["audio"]}
                        onPick={(model, verified) => {
                          onPick(ep.id, model, verified);
                          setOpen(false);
                        }}
                      />
                    )}
                  </div>
                )}
              </div>
            ))
          )}
          </div>,
          document.body,
        )}
    </div>
  );
}

/** 长列表最多先铺这么多条，剩下的靠搜索缩小，避免一次渲染两百个按钮。 */
const LIST_CAP = 40;

/** 超过这个数量才给搜索框——本地的十几个模型直接看就行，多一个框反而碍事。 */
const SEARCH_FROM = 12;

/**
 * 某个接入点下的模型列表（展开时才挂载，收起来就卸载）。
 *
 * 搜索状态放在这个组件里面而不是父组件里，这样收起再展开会自动清空关键词——
 * 否则切到另一个接入点时会带着上一个的关键词，看起来像「这个地址下没有模型」。
 */
function ModelList({
  list,
  kinds,
  excludeKinds,
  allowShowAll = true,
  selectedId,
  onPick,
}: {
  list: ModelInfo[];
  /** 只列这些类型；和 `excludeKinds` 互斥，调用方只传一个。 */
  kinds?: ModelKind[];
  /** 不列这些类型。 */
  excludeKinds?: ModelKind[];
  /** 是否给「显示全部」。语音不给：它必须一直是过滤后的。 */
  allowShowAll?: boolean;
  /** 当前选中的模型 id；这个接入点没被选中时传 null */
  selectedId: string | null;
  onPick: (model: string, verified?: boolean) => void;
}) {
  const [q, setQ] = useState("");
  // 「显示全部」只给图像/视频选择器：分类靠命名，可能漏判，不能让人因为猜错而选不到
  // 自己明明有的模型。对话选择器**不给**这个口子——它的目的就是把媒体模型挡在外面。
  // 语音也不给：语音槽位只认语音模型，手动填名字是另一条路（见 `ManualModel`）。
  const [showAll, setShowAll] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  const filtered = kinds
    ? list.filter((m) => kinds.includes(m.kind))
    : excludeKinds
      ? list.filter((m) => !excludeKinds.includes(m.kind))
      : list;
  const visible = showAll ? list : filtered;
  const hidden = list.length - filtered.length;
  const searchable = visible.length > SEARCH_FROM;

  // 列表长就把光标直接放进搜索框。自动聚焦在这里不会打断用户：
  // 下拉框本来就是用户主动点开的，下一步的动作就是找模型。
  useEffect(() => {
    if (searchable) inputRef.current?.focus();
  }, [searchable]);

  // 空格分隔的多个词要**全部命中**，这样「qwen 7b」能翻出
  // `Qwen/Qwen2.5-7B-Instruct`——单次 substring 匹配做不到这一点，
  // 而模型名里的词恰好是散开的（厂商 / 系列 / 参数量）。
  const tokens = q.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const hits = tokens.length
    ? visible.filter((m) => {
        // 显示名和 ID 都参与搜索：用户记得住哪个就搜哪个。
        const hay = `${m.id} ${m.label ?? ""}`.toLowerCase();
        return tokens.every((t) => hay.includes(t));
      })
    : visible;
  const shown = hits.slice(0, LIST_CAP);

  return (
    <>
      {/* 搜索条要跟着滚动钉在顶上，底下滚过去的模型名会从半透明的 bg-panel
          里透上来；套上 menu-pop 让它和浮层本身同浓度、再加一层模糊。 */}
      {searchable && (
        <div className="menu-pop sticky top-0 z-10 bg-panel px-2 pb-1 pt-1.5">
          <input
            ref={inputRef}
            value={q}
            onChange={(e) => setQ(e.target.value)}
            // 回车选中第一条。搜出唯一一条时就不用再伸鼠标点一下了。
            onKeyDown={(e) => {
              if (e.key === "Enter" && hits.length > 0) {
                e.preventDefault();
                onPick(hits[0].id, true);
              }
            }}
            placeholder={`在 ${visible.length} 个模型里找…`}
            className="w-full rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/70 focus:border-accent"
          />
        </div>
      )}

      {shown.map((m) => (
        <button
          key={m.id}
          onClick={() => onPick(m.id, true)}
          // 目录模型只显示显示名；原始 ID 收进悬停提示（2026-12-17 用户定）。
          // 之前 ID 是行尾不收缩的灰字，长 ID 会把左边显示名挤到只剩 0 宽。
          data-tip={m.label && m.label !== m.id ? m.id : undefined}
          className={`flex w-full cursor-pointer items-baseline gap-2 py-1 pl-8 pr-3 text-left text-[13px] hover:bg-accent-soft/50 ${
            m.id === selectedId ? "text-accent" : ""
          }`}
        >
          <span className="min-w-0 flex-1 truncate">{m.label ?? m.id}</span>
          {/* 实时列表没有 display name，照旧把服务商给的 family 当次要信息。 */}
          {m.family && (
            <span className="shrink-0 text-[11px] text-muted">{m.family}</span>
          )}
          {m.size != null && (
            <span className="shrink-0 text-[11px] text-muted">{fmtSize(m.size)}</span>
          )}
        </button>
      ))}

      {visible.length === 0 && (
        <div className="selectable px-3 py-2 text-[12px] leading-relaxed text-muted">
          {kinds
            ? `这个模型服务商下没有识别为${kindsLabel(kinds)}模型的模型。`
            : excludeKinds
              ? "这个模型服务商下没有可用的对话模型。"
              : "这个模型服务商下没有可用的模型。"}
        </div>
      )}

      {hits.length === 0 && visible.length > 0 && (
        <div className="selectable px-3 py-2 text-[12px] leading-relaxed text-muted">
          这个 AI 模型下没有匹配「{q.trim()}」的模型。
          <br />
          模型名要写服务商那边的完整 id（比如硅基流动是 <code>Qwen/Qwen2.5-7B-Instruct</code>），
          但这里只搜你记得住的那部分就行，比如「qwen」。
        </div>
      )}

      {hits.length > LIST_CAP && (
        <div className="px-3 py-1.5 text-[11px] text-muted">
          还有 {hits.length - LIST_CAP} 个没铺开，输入关键词缩小范围。
        </div>
      )}

      {kinds && hidden > 0 && allowShowAll && (
        <button
          onClick={() => setShowAll((v) => !v)}
          className="w-full cursor-pointer border-t border-line/60 px-3 py-2 text-left text-[12px] text-accent hover:bg-accent-soft/40"
        >
          {showAll
            ? `只看识别为${kindsLabel(kinds)}模型的模型`
            : `显示全部 ${list.length} 个模型（另有 ${hidden} 个不像${kindsLabel(kinds)}模型）`}
        </button>
      )}
      {/* 语音不给「显示全部」，但得让人知道列表被筛过、少了几条。 */}
      {kinds && hidden > 0 && !allowShowAll && (
        <div className="border-t border-line/60 px-3 py-2 text-[11px] leading-relaxed text-muted">
          另有 {hidden} 个不像{kindsLabel(kinds)}模型的模型已隐藏。确实要用的名字可以在下面手动填。
        </div>
      )}
    </>
  );
}

/**
 * 手动填模型名。只在语音识别 / 配音选择器里出现：`/v1/models` 经常不列
 * ASR 和 TTS 模型，只靠列表就会「明明配了 whisper / tts-1 却选不到」。
 *
 * 列表里**有**、但被识别成别的类型的名字仍然拒绝——那是手动绕过过滤，
 * 不是补漏。列表里没有的名字按「未验证」保存：能不能识别以实际调用为准。
 */
function ManualModel({
  list,
  kinds,
  onPick,
}: {
  /** 还没拉到列表（或拉取失败）时是 undefined：此时什么都只能算未验证。 */
  list: ModelInfo[] | undefined;
  /** 这个槽位接受的模型类型（语音识别 = audio，配音 = speech）。 */
  kinds: ModelKind[];
  onPick: (model: string, verified: boolean) => void;
}) {
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const name = value.trim();
  const what = kindsLabel(kinds);

  function submit() {
    if (!name) return;
    const hit = list?.find((m) => m.id === name);
    if (hit && !kinds.includes(hit.kind)) {
      setError(
        `「${name}」在模型列表里被识别为${KIND_LABEL[hit.kind]}模型，不能用于${what}。`,
      );
      return;
    }
    setError(null);
    onPick(name, hit != null && kinds.includes(hit.kind));
  }

  return (
    <div className="border-t border-line/60 px-3 py-2">
      <div className="flex items-center gap-1.5">
        <input
          value={value}
          onChange={(e) => {
            setValue(e.target.value);
            setError(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              submit();
            }
          }}
          placeholder={`手动输入${what}模型名`}
          className="min-w-0 flex-1 rounded border border-line bg-canvas px-2 py-1 text-[12px] outline-none placeholder:text-muted/70 focus:border-accent"
        />
        <button
          onClick={submit}
          disabled={!name}
          className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[12px] hover:border-accent disabled:cursor-not-allowed disabled:opacity-50"
        >
          使用
        </button>
      </div>
      <div className="mt-1 text-[11px] leading-relaxed text-muted">
        列表里没有也能填（很多服务商不列{what}模型）。手动填的会标「未验证」，能不能识别以实际调用为准。
      </div>
      {error && (
        <div className="mt-1 selectable text-[11px] leading-relaxed text-danger">{error}</div>
      )}
    </div>
  );
}
