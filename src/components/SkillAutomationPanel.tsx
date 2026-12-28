import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { api, errText } from "../lib/ipc";
import type {
  ArchivedSkill,
  Endpoint,
  SkillAutomation,
  SkillCuratorSettings,
  SkillIndexSettings,
  SkillReviewSettings,
  SkillReviewStatus,
} from "../types";
import { Notice, type NoticeData } from "./Notice";
import { ModelPicker } from "./ModelPicker";
import { ChevronLeft, SkillsIcon } from "./icons";

/** 和设置页同款的滑动开关。 */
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

function NumberField({
  label,
  value,
  min,
  max,
  unit,
  disabled,
  onChange,
}: {
  label: string;
  value: number;
  min: number;
  max: number;
  unit: string;
  disabled?: boolean;
  onChange: (value: number) => void;
}) {
  return (
    <label className="block">
      <span className="mb-1 block text-[11px] text-muted">{label}</span>
      <span className="flex items-center gap-1.5">
        <input
          type="number"
          min={min}
          max={max}
          value={value}
          disabled={disabled}
          onChange={(e) => {
            const next = Number(e.target.value);
            onChange(Number.isFinite(next) ? next : min);
          }}
          className="w-full rounded border border-line bg-transparent px-2.5 py-1.5 text-[12px] text-ink outline-none focus:border-accent disabled:cursor-not-allowed disabled:opacity-50"
        />
        <span className="shrink-0 text-[11px] text-muted">{unit}</span>
      </span>
      <span className="mt-1 block text-[10px] text-muted/80">
        {min}–{max}
      </span>
    </label>
  );
}

function timeLabel(seconds: number | null): string {
  if (!seconds) return "还没跑过";
  return new Date(seconds * 1000).toLocaleString();
}

function reviewOutcomeLabel(outcome: SkillReviewStatus["outcome"]): string {
  switch (outcome) {
    case "draft":
      return "已写待审核草稿";
    case "none":
      return "没有写草稿";
    case "failed":
      return "评审失败";
    default:
      return "—";
  }
}

function Card({
  title,
  extra,
  children,
}: {
  title: string;
  extra?: React.ReactNode;
  children: React.ReactNode;
}) {
  return (
    <section className="rounded-lg border border-line/70 bg-panel/40 p-3.5">
      <div className="mb-2.5 flex items-center gap-3">
        <h3 className="min-w-0 flex-1 text-[12px] font-medium text-ink">{title}</h3>
        {extra}
      </div>
      {children}
    </section>
  );
}

function SwitchRow({
  title,
  description,
  on,
  disabled,
  onChange,
}: {
  title: string;
  description: string;
  on: boolean;
  disabled?: boolean;
  onChange: (on: boolean) => void;
}) {
  return (
    <div className="flex items-start gap-3 py-1.5">
      <div className="min-w-0 flex-1">
        <div className="text-[12px] text-ink">{title}</div>
        <div className="mt-0.5 text-[11px] leading-relaxed text-muted">{description}</div>
      </div>
      <Switch on={on} disabled={disabled} onChange={onChange} />
    </div>
  );
}

/**
 * 「自动沉淀」和「技能维护」的设置面板。
 *
 * 三块的共同点：左边栏点进来，主区盖一屏，和其它技能视图一样进视图历史。
 * 设置本身是应用的设置（存在 `meta` 表），不跟会话走；只有「当前范围的状态」
 * （过期数、归档记录）跟着这里的 `sessionId` 走。
 *
 * 自动沉淀只写 `.drafts/` 待审核草稿——面板的说明里必须把这句话写死，不能让
 * 用户以为打开它模型就能改正在生效的技能。
 */
export function SkillAutomationPanel({
  kind,
  sessionId,
  onBack,
  onSkillsChanged,
  notice,
  onDismissNotice,
}: {
  kind: "review" | "curator" | "index";
  sessionId: string | null;
  onBack: () => void;
  /** 跑完技能维护/恢复归档之后，让 App 重读技能列表。 */
  onSkillsChanged: () => void;
  /** 技能界面的提示（比如刚进技能界面时读列表失败）。 */
  notice: NoticeData | null;
  onDismissNotice: () => void;
}) {
  const [data, setData] = useState<SkillAutomation | null>(null);
  const [review, setReview] = useState<SkillReviewSettings | null>(null);
  const [curator, setCurator] = useState<SkillCuratorSettings | null>(null);
  const [index, setIndex] = useState<SkillIndexSettings | null>(null);
  const [endpoints, setEndpoints] = useState<Endpoint[]>([]);
  const [busy, setBusy] = useState(false);
  const [testing, setTesting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);

  async function load() {
    try {
      const next = await api.getSkillAutomation(sessionId);
      setData(next);
      setReview(next.review);
      setCurator(next.curator);
      setIndex(next.index);
      setError(null);
      // 接入点列表只为「评审模型」那一栏服务；读不到就只让用户跟随会话，
      // 不值得因为它把整个面板变成错误页。
      void api
        .listEndpoints()
        .then(setEndpoints)
        .catch(() => setEndpoints([]));
    } catch (e) {
      setError(errText(e));
    }
  }

  useEffect(() => {
    setData(null);
    setReview(null);
    setCurator(null);
    setIndex(null);
    setNote(null);
    void load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [kind, sessionId]);

  // 后台评审和技能维护跑完都会发这条事件：重读「上次评审」、过期数和归档记录。
  // 只换 `data`，不动下面几份表单——用户可能正在改设置，整份重读会把输入冲掉。
  useEffect(() => {
    let alive = true;
    let off: (() => void) | undefined;
    void listen("skills-changed", () => {
      void api
        .getSkillAutomation(sessionId)
        .then((next) => {
          if (alive) setData(next);
        })
        .catch(() => {
          // 后台刷新失败就当没发生：面板里现有的内容还是上一次读到的。
        });
    }).then((fn) => {
      if (alive) off = fn;
      else fn();
    });
    return () => {
      alive = false;
      off?.();
    };
  }, [sessionId]);

  const reviewDirty =
    data !== null &&
    review !== null &&
    JSON.stringify(review) !== JSON.stringify(data.review);
  const curatorDirty =
    data !== null &&
    curator !== null &&
    JSON.stringify(curator) !== JSON.stringify(data.curator);
  const indexDirty =
    data !== null &&
    index !== null &&
    JSON.stringify(index) !== JSON.stringify(data.index);
  // 指定了接入点却没填模型：后端会拒绝，界面上先别让人点。
  const reviewModelIncomplete =
    review !== null && !!review.endpointId && !review.model?.trim();

  async function saveReview() {
    if (!review) return;
    if (reviewModelIncomplete) {
      setError("指定评审模型服务商时，还要填模型名。");
      return;
    }
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const saved = await api.setSkillReviewSettings(review);
      setReview(saved);
      setData((prev) => (prev ? { ...prev, review: saved } : prev));
      setNote("已保存。");
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function saveCurator() {
    if (!curator) return;
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const saved = await api.setSkillCuratorSettings(curator);
      setCurator(saved);
      setData((prev) => (prev ? { ...prev, curator: saved } : prev));
      setNote("已保存。");
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function saveIndex() {
    if (!index) return;
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const saved = await api.setSkillIndexSettings(index);
      setIndex(saved);
      setData((prev) => (prev ? { ...prev, index: saved } : prev));
      setNote("已保存。下一轮对话生效。");
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  /** 「取消」：丢掉本次未保存的修改，恢复成上次读取/保存的值，留在本页
   *  （和子 Agent 设置页的取消/保存同一套；用户 2026-12-11 定）。 */
  function cancelReview() {
    if (!data) return;
    setReview(data.review);
    setError(null);
    setNote(null);
  }

  function cancelCurator() {
    if (!data) return;
    setCurator(data.curator);
    setError(null);
    setNote(null);
  }

  function cancelIndex() {
    if (!data) return;
    setIndex(data.index);
    setError(null);
    setNote(null);
  }

  async function testReviewModel() {
    if (!review) return;
    setTesting(true);
    setError(null);
    setNote(null);
    try {
      const probe = await api.testSkillReviewModel({
        sessionId,
        endpointId: review.endpointId,
        model: review.model,
      });
      if (probe.ok) {
        setNote(probe.detail);
      } else {
        setError(probe.detail);
      }
    } catch (e) {
      setError(errText(e));
    } finally {
      setTesting(false);
    }
  }

  async function runNow() {
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      const report = await api.runSkillCurator();
      await load();
      onSkillsChanged();
      setNote(
        `检查完成：新标过期 ${report.staleMarked} 条，归档 ${report.archived} 条。` +
          (report.failed > 0 ? `有 ${report.failed} 条没处理成功，下次检查会再试。` : ""),
      );
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function restore(entry: ArchivedSkill) {
    setBusy(true);
    setError(null);
    setNote(null);
    try {
      await api.restoreArchivedSkill({
        sessionId,
        scope: entry.origin === "global" ? "global" : "project",
        origin: entry.origin,
        archiveName: entry.archiveName,
      });
      await load();
      onSkillsChanged();
      setNote(`「${entry.name}」已恢复。`);
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  const title =
    kind === "review" ? "自动沉淀" : kind === "curator" ? "技能维护" : "提示词索引";

  return (
    // 整屏盖在主区画布里面，不能再铺一层画布：两层半透明白底叠起来会把
    // 背景图闷死，和会话界面不一致（用户 2026-12-11 定）。没有外观时
    // `bg-canvas` 仍是实色。
    <div className="absolute inset-0 z-30 flex flex-col bg-canvas" data-surface="none">
      <header className="flex items-center gap-3 border-b border-line/50 px-5 py-2.5">
        <button
          onClick={onBack}
          className="flex shrink-0 cursor-pointer items-center gap-1 rounded-md border border-line px-2 py-1 text-[12px] text-muted hover:border-accent hover:text-accent"
        >
          <ChevronLeft className="h-3.5 w-3.5" />
          技能
        </button>
        <SkillsIcon className="h-4 w-4 shrink-0 text-accent" />
        <span className="min-w-0 flex-1 truncate text-[13px] font-medium">{title}</span>
      </header>

      {notice && (
        <div className="shrink-0 px-5 pt-2.5">
          <Notice notice={notice} onDismiss={onDismissNotice} />
        </div>
      )}

      {/* 内容框跟内容走、不撑满：内容少时到内容结束就停，底条紧跟其后；
          内容多时才封顶到可用高度、框内滚动（用户 2026-12-11 定）。 */}
      <div className="min-h-0 overflow-y-auto px-6 py-5">
        <div className="mx-auto w-full max-w-[760px] space-y-3">
          {!data || !review || !curator || !index ? (
            <div className="py-10 text-center text-[12px] text-muted">
              {error ?? "读取中…"}
            </div>
          ) : kind === "review" ? (
            <>
              <Card title="开关">
                <SwitchRow
                  title="自动沉淀"
                  description="一轮正常结束后，按下面的门槛看这一轮的轨迹；值得沉淀就另开一次后台评审，写成待审核草稿。"
                  on={review.enabled}
                  disabled={busy}
                  onChange={(on) => setReview({ ...review, enabled: on })}
                />
              </Card>

              <Card title="触发条件">
                <div className="grid grid-cols-3 gap-3">
                  <NumberField
                    label="成功调用达到"
                    value={review.minCalls}
                    min={2}
                    max={50}
                    unit="次"
                    disabled={busy || !review.enabled}
                    onChange={(minCalls) => setReview({ ...review, minCalls })}
                  />
                  <NumberField
                    label="每个会话最多评审"
                    value={review.maxPerSession}
                    min={1}
                    max={20}
                    unit="次"
                    disabled={busy || !review.enabled}
                    onChange={(maxPerSession) =>
                      setReview({ ...review, maxPerSession })
                    }
                  />
                  <NumberField
                    label="两次评审间隔"
                    value={review.cooldownMinutes}
                    min={0}
                    max={1440}
                    unit="分钟"
                    disabled={busy || !review.enabled}
                    onChange={(cooldownMinutes) =>
                      setReview({ ...review, cooldownMinutes })
                    }
                  />
                </div>
                <div className="mt-2.5 rounded border border-line/60 bg-canvas/60 px-2.5 py-2 text-[11px] leading-relaxed text-muted">
                  出现「失败后用同一个工具成功」或者「同一个动作反复跑」时，门槛会自动降低
                  2 次。用户的话太短、斜杠命令、这一轮已经写过草稿，都不触发。
                </div>
              </Card>

              <Card
                title="评审模型"
                extra={
                  // 「跟随当前会话」= 不指定接入点，评审沿用这一轮的模型。
                  // 位置样式和子 Agent 设置页的「继承调用方」一致（用户 2026-12-11 定）。
                  <button
                    type="button"
                    onClick={() =>
                      setReview({ ...review, endpointId: null, model: null })
                    }
                    disabled={busy || !review.enabled}
                    className={`cursor-pointer rounded px-2 py-0.5 text-[11px] disabled:cursor-not-allowed disabled:opacity-50 ${
                      review.endpointId === null
                        ? "bg-selected text-ink"
                        : "text-muted hover:text-ink"
                    }`}
                  >
                    跟随当前会话
                  </button>
                }
              >
                {/* 服务商和模型合成一个控件，和子 Agent 设置页同一套选择器；
                    弹层自带 Kivai 主题，深色下不会跳出系统样式（用户 2026-12-11 定）。 */}
                <ModelPicker
                  endpoints={endpoints}
                  activeEndpointId={review.endpointId}
                  activeModel={review.model}
                  emptyLabel={review.endpointId === null ? "跟随当前会话" : "选模型"}
                  disabled={busy || !review.enabled}
                  useDirectory
                  onPick={(endpointId, model) =>
                    setReview({ ...review, endpointId, model })
                  }
                />
                <div className="mt-2.5 flex flex-wrap items-center gap-2">
                  <button
                    onClick={() => void testReviewModel()}
                    disabled={busy || testing || reviewModelIncomplete}
                    className="cursor-pointer rounded border border-line px-2.5 py-1 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    {testing ? "测试中…" : "测试这个模型"}
                  </button>
                  <span className="text-[11px] text-muted">
                    用评审提示词问一次，确认它会按格式回 JSON。
                  </span>
                </div>
                <div className="mt-2.5 rounded border border-line/60 bg-canvas/60 px-2.5 py-2 text-[11px] leading-relaxed text-muted">
                  默认跟随当前会话。评审要模型严格输出 JSON，能力太弱的小模型可能一直失败；
                  失败原因会显示在「上次评审」里。指定的模型服务商被删或读不到 Key 时，
                  自动回到当前会话的模型。
                </div>
              </Card>

              <Card title="上次评审">
                {data.reviewStatus.lastAt ? (
                  <>
                    <div className="flex flex-wrap items-baseline gap-2 text-[11px] text-muted">
                      <span>{timeLabel(data.reviewStatus.lastAt)}</span>
                      <span className="text-ink">
                        {reviewOutcomeLabel(data.reviewStatus.outcome)}
                      </span>
                    </div>
                    {data.reviewStatus.detail && (
                      <div className="mt-1.5 break-words text-[11px] leading-relaxed text-muted">
                        {data.reviewStatus.detail}
                      </div>
                    )}
                  </>
                ) : (
                  <div className="text-[11px] leading-relaxed text-muted">
                    还没有评审过。触发一次之后，这里会显示写下了哪份草稿，或者为什么没有写。
                    信号不够、被节流挡住的轮次不算「评审过」。
                  </div>
                )}
              </Card>

              <div className="rounded-lg border border-accent/30 bg-accent-soft/20 px-3.5 py-3 text-[11px] leading-relaxed text-muted">
                自动沉淀<strong className="text-ink">只写待审核草稿</strong>
                ，不改任何正在生效的技能。草稿出现在左栏「待审核」里，你采纳之后才算技能。
                只有深度AI 开着、这一轮正常结束时才会触发；评审时会把这一轮的工具轨迹
                和回答节选发给评审模型。
              </div>

            </>
          ) : kind === "index" ? (
            <>
              <Card title="清单上限">
                <div className="grid grid-cols-3 gap-3">
                  <NumberField
                    label="最多列出"
                    value={index.maxEntries}
                    min={10}
                    max={500}
                    unit="条"
                    disabled={busy}
                    onChange={(maxEntries) => setIndex({ ...index, maxEntries })}
                  />
                </div>
                <div className="mt-2.5 rounded border border-line/60 bg-canvas/60 px-2.5 py-2 text-[11px] leading-relaxed text-muted">
                  每轮对话开头都会把一份技能清单塞进提示词，一条只有名字和一句描述。
                  这个数决定清单最多占多少行；超出的按优先级截掉，低优先级的技能还在，
                  模型用 <strong className="text-ink">list</strong> 或{" "}
                  <strong className="text-ink">search</strong> 照样能找到。
                </div>
              </Card>

              <div className="rounded-lg border border-line/60 px-3.5 py-3 text-[11px] leading-relaxed text-muted">
                调小能省每轮的固定开销，但技能多的时候，模型不容易想起不在清单里的技能。
                保存后下一轮生效。
                <br />
                项目根目录有 <code>AGENTS.md</code> 时，认为项目自己讲技能，不列
                项目自带的 <code>.agents/skills</code>；没有就照常扫描建索引。
                <code>.kivai/skills</code> 和全局技能始终照常。
              </div>

            </>
          ) : (
            <>
              <Card title="开关">
                <SwitchRow
                  title="技能维护"
                  description="按下面的间隔定期看一遍技能，把长期没用过的标成「过期」。默认关。"
                  on={curator.enabled}
                  disabled={busy}
                  onChange={(on) => setCurator({ ...curator, enabled: on })}
                />
                <div className="my-1 border-t border-line/50" />
                <SwitchRow
                  title="自动归档过期技能"
                  description="从最后一次使用算起，超过下面的「多久没用就归档」、而且确实被模型读过，才移进 .archive/。默认关——只标过期。"
                  on={curator.autoArchive}
                  disabled={busy || !curator.enabled}
                  onChange={(autoArchive) => setCurator({ ...curator, autoArchive })}
                />
                <div className="mt-2.5 rounded border border-line/60 bg-canvas/60 px-2.5 py-2 text-[11px] leading-relaxed text-muted">
                  维护范围：全局技能，以及项目里 Kivai 沉淀的技能（.kivai/skills）。
                  项目自带的 .agents/skills 默认不碰；在技能编辑器里逐条允许
                  「Kivai 维护」之后才纳入。
                </div>
              </Card>

              <Card title="时间参数">
                <div className="grid grid-cols-3 gap-3">
                  <NumberField
                    label="检查间隔"
                    value={curator.intervalHours}
                    min={1}
                    max={720}
                    unit="小时"
                    disabled={busy || !curator.enabled}
                    onChange={(intervalHours) =>
                      setCurator({ ...curator, intervalHours })
                    }
                  />
                  <NumberField
                    label="多久没用算过期"
                    value={curator.staleDays}
                    min={1}
                    max={3650}
                    unit="天"
                    disabled={busy || !curator.enabled}
                    onChange={(staleDays) =>
                      setCurator({
                        ...curator,
                        staleDays,
                        // 归档期限不能比过期还短，否则一过期就直接归档。
                        archiveDays: Math.max(curator.archiveDays, staleDays),
                      })
                    }
                  />
                  <NumberField
                    label="多久没用就归档"
                    value={curator.archiveDays}
                    min={curator.staleDays}
                    max={3650}
                    unit="天"
                    disabled={busy || !curator.enabled || !curator.autoArchive}
                    onChange={(archiveDays) =>
                      setCurator({ ...curator, archiveDays })
                    }
                  />
                </div>
                <div className="mt-2.5 rounded border border-line/60 bg-canvas/60 px-2.5 py-2 text-[11px] leading-relaxed text-muted">
                  技能第一次被看到时开始计时；从没被模型读过的技能只会标过期，
                  <strong className="text-ink">永远不会自动归档</strong>。
                  归档期限从最后一次使用算起，不能短于「多久没用算过期」。
                  固定和锁定的技能不参与维护。
                </div>
              </Card>

              <Card
                title="当前状态"
                extra={
                  <button
                    onClick={() => void runNow()}
                    disabled={busy}
                    className="cursor-pointer rounded border border-line px-2.5 py-1 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    立即检查
                  </button>
                }
              >
                <div className="grid grid-cols-2 gap-x-4 gap-y-1.5 text-[11px] text-muted">
                  <span>
                    上次检查：
                    <span className="text-ink">{timeLabel(data.status.lastRunAt)}</span>
                  </span>
                  <span>
                    下次自动检查：
                    <span className="text-ink">
                      {data.status.nextDueAt
                        ? timeLabel(data.status.nextDueAt)
                        : "总开关关着"}
                    </span>
                  </span>
                  <span>
                    已标过期：
                    <span className="text-ink">{data.status.stale}</span> 条
                  </span>
                  <span>
                    已归档：
                    <span className="text-ink">{data.status.archived}</span> 条
                  </span>
                </div>
                {(note || error) && (
                  <div
                    className={`mt-2.5 whitespace-pre-wrap break-words rounded border px-2.5 py-2 text-[11px] ${
                      error
                        ? "border-danger/40 bg-danger/5 text-danger"
                        : "border-accent/40 bg-accent-soft/20 text-accent"
                    }`}
                  >
                    {error ?? note}
                  </div>
                )}
              </Card>

              <Card title={`归档记录（${data.archived.length}）`}>
                {data.archived.length === 0 ? (
                  <div className="text-[11px] leading-relaxed text-muted">
                    还没有归档记录。归档只是把技能目录移进 .archive/，不删文件；
                    这里恢复会把目录挪回原位。
                  </div>
                ) : (
                  <div className="space-y-1">
                    {data.archived.map((entry) => (
                      <div
                        key={`${entry.origin}:${entry.archiveName}`}
                        className="flex items-center gap-2 rounded border border-line/50 px-2 py-1.5"
                      >
                        <span className="min-w-0 flex-1">
                          <span className="block truncate text-[12px] text-ink">
                            {entry.name}
                          </span>
                          <span className="block truncate text-[10px] text-muted">
                            {entry.description || "没有描述"} · 归档于 {entry.archivedAt}
                          </span>
                        </span>
                        <button
                          onClick={() => void restore(entry)}
                          disabled={busy}
                          className="shrink-0 cursor-pointer rounded border border-line px-2 py-1 text-[11px] text-muted hover:border-accent hover:text-accent disabled:cursor-not-allowed disabled:opacity-50"
                        >
                          恢复
                        </button>
                      </div>
                    ))}
                  </div>
                )}
              </Card>

              <div className="rounded-lg border border-line/60 px-3.5 py-3 text-[11px] leading-relaxed text-muted">
                归档<strong className="text-ink">只移动目录、不删除</strong>
                ，随时可以在上面恢复。技能维护不调模型：什么时候算过期、什么时候归档，
                都是固定时间阈值算出来的。手动「立即检查」不受总开关限制，但仍然要
                打开「自动归档」才会移动目录。
              </div>

              {error && (
                <div className="whitespace-pre-wrap break-words rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[11px] text-danger">
                  {error}
                </div>
              )}

            </>
          )}

          {error && (!data || !review || !curator || !index) && (
            <div className="rounded border border-danger/40 bg-danger/5 px-2.5 py-2 text-[11px] text-danger">
              {error}
            </div>
          )}
        </div>
      </div>

      {/* 底部操作条固定在滚动区外（用户 2026-12-11 定）：内容怎么滚，取消/保存
          都不动；和上面的内容列同宽，按钮右边缘对齐。 */}
      {data && review && curator && index && (
        <footer className="border-t border-line/50 px-6">
          <div className="mx-auto flex w-full max-w-[760px] items-center gap-2 py-2.5">
            {kind === "review" ? (
              <>
                {reviewModelIncomplete && (
                  <span className="text-[11px] text-muted">选了模型服务商还要填模型</span>
                )}
                {reviewDirty && !reviewModelIncomplete && (
                  <span className="text-[11px] text-muted">有未保存的修改</span>
                )}
                {note && <span className="text-[11px] text-accent">{note}</span>}
                <div className="ml-auto flex items-center gap-2">
                  <button
                    onClick={cancelReview}
                    disabled={busy}
                    className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    取消
                  </button>
                  <button
                    onClick={() => void saveReview()}
                    disabled={busy || !reviewDirty || reviewModelIncomplete}
                    className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
                  >
                    {busy ? "保存中…" : "保存"}
                  </button>
                </div>
              </>
            ) : kind === "index" ? (
              <>
                {indexDirty && (
                  <span className="text-[11px] text-muted">有未保存的修改</span>
                )}
                {note && <span className="text-[11px] text-accent">{note}</span>}
                {error && <span className="text-[11px] text-danger">{error}</span>}
                <div className="ml-auto flex items-center gap-2">
                  <button
                    onClick={cancelIndex}
                    disabled={busy}
                    className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    取消
                  </button>
                  <button
                    onClick={() => void saveIndex()}
                    disabled={busy || !indexDirty}
                    className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
                  >
                    {busy ? "保存中…" : "保存"}
                  </button>
                </div>
              </>
            ) : (
              <>
                {curatorDirty && (
                  <span className="text-[11px] text-muted">有未保存的修改</span>
                )}
                {note && !error && (
                  <span className="text-[11px] text-accent">{note}</span>
                )}
                <div className="ml-auto flex items-center gap-2">
                  <button
                    onClick={cancelCurator}
                    disabled={busy}
                    className="cursor-pointer rounded px-3.5 py-1.5 text-[12px] text-muted hover:text-ink disabled:cursor-not-allowed disabled:opacity-50"
                  >
                    取消
                  </button>
                  <button
                    onClick={() => void saveCurator()}
                    disabled={busy || !curatorDirty}
                    className="cursor-pointer rounded bg-accent px-3.5 py-1.5 text-[12px] font-medium text-white hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-40"
                  >
                    {busy ? "保存中…" : "保存"}
                  </button>
                </div>
              </>
            )}
          </div>
        </footer>
      )}
    </div>
  );
}
