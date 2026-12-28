import type { ToolAskKind, Verdict } from "../types";

/**
 * 「它想动你的东西」的确认框 —— **闸门本身，不是编辑器**。
 *
 * ## 它为什么必须存在
 *
 * 深度AI 现在能写文件（`kivai_write_file`）、跑命令（`kivai_run_command`）、
 * 用终端执行 PowerShell 命令（`kivai_shell`），也能操作正在运行的应用
 * （`kivai_ui_act`）。
 * 启动程序（`kivai_launch_app`）和新建文件**不走这个框**：打开成品应用是用户
 * 2026-10-17 定的、新建文件是 2026-10-21 定的，这两类直接放行；聚焦窗口也不走。
 * 没有这个框的话，「它到底干了什么」就只能事后去磁盘上翻——而那时候已经晚了。
 * 所以剩下的这些事仍然是硬的：**执行之前得让用户看见**。
 * 后端在工具真正执行之前停下来，推一条 `toolConfirm` 事件，然后挂在 await 上等这条
 * 命令的答复（`lib/ipc.ts` 的 `confirmTool`）。
 *
 * ## 九档，一套壳：判据只有 `kind` 一处
 *
 * | `kind` | 标题 | 摆什么 | 按钮 |
 * |---|---|---|---|
 * | `create` | 它想写一个新文件 | 新内容 | （正常路径不弹框） |
 * | `overwrite` | 它想改掉一个已有的文件 | **旧内容** + 新内容 | 拒绝 / 本轮都允许所有文件改动 / 允许这一次 |
 * | `edit` | 它想修改一个文件 | **旧片段** + 新片段（文件其余部分不动） | 同上（两档共用一次本轮放行） |
 * | `run` | 它想运行一条命令 | **逐字的命令行** | 拒绝 / 本轮都允许这个程序 / 允许这一次 |
 * | `shell` | 它想用终端执行一条命令 | **逐字的 PowerShell 命令** | 拒绝 / 本轮都允许这个目录里的终端命令 / 允许运行 |
 * | `mcp` | 它想调用一个外部工具 | 这次调用的参数 | 拒绝 / 本轮都允许这个工具 / 总是允许这个工具 / 允许这一次 |
 * | `ui` | 它想操作一个正在运行的应用 | 目标窗口/控件条件 + 动作 + 输入的值/按键 | 拒绝 / 本轮都允许操作这个窗口 / 允许操作 |
 * | `extension` | 一个扩展想读写文件或联网 | 要写入的内容 / HTTP 请求 | 拒绝 / 允许这一次 |
 * | `media` | 它想生成一张图片 / 一段视频 / 一段配音 | **这次要发送的完整内容** | 拒绝 / 允许生成 |
 *
 * 每一档（**扩展那一档除外**）都另有一个**本轮全部允许**：这一轮剩下的调用
 * 全都不再问，包括终端和界面。它比「本轮都允许…」宽得多，所以单独放在最左边、
 * 样式最轻，而且点完之后状态栏会一直挂着徽标，用户可以随时收回（`revokeAutoApprove`）。
 * 扩展动作没有本轮/持久放行：清单是声明式的，按范围放行等于把那一层保证放开。
 *
 * 九档的风险不一样：新建最坏是多出一个文件（已放行），覆盖/精确替换是有东西会被
 * 改掉，跑命令是这台电脑上会跑起一件事来（而且它完全可能顺手写盘——白名单里那几条
 * 不会，但「白名单之外」那些能干什么是从命令本身看出来的，不是这里能保证的）。
 * 终端那一档比跑命令更宽：它**什么都能做**——删、移、装、改系统设置、联网——而且
 * 工作目录只是起点，不是沙箱。所以它的本轮放行只到「这个目录、这一轮」，没有
 * 「总是允许」。至于 MCP：真正干活的是**另一个进程/另一台服务器**，Kivai 只是把
 * 参数原样交过去；用户可以本轮放行这一个工具，也可以在配置里让它持久放行。
 * 标题分开写就是为了让用户扫一眼就知道这一下点下去会不会动到他已有的东西。
 *
 * `ui` 问的是「要不要让它在那个正在运行的应用里做这一下」。窗口/控件条件按逐字
 * 一致匹配，执行时会用同一套条件重新找；找不到或找到多个就失败，**不会换成别的
 * 控件**。放行按**窗口**（标题 + PID）算：同一个窗口里的连续动作只问第一次，
 * 换窗口照问。聚焦窗口和只读的列窗口/列控件/等待不弹这个框。
 *
 * `media` 问的是「要不要把这次生成发给图像/视频/配音模型」。默认会问；用户已经
 * 开了「完全权限」或点过「本轮全部允许」时，它和别的档一样不再弹。框里摆的是
 * 完整提示词或要念的文本（后端已经限过长度，到这儿一定显示得全），摘要里是
 * 接入点、模型、尺寸/比例/时长/音色和是否带参考图。
 *
 * **判据是 `kind`，不是 `existing !== null`。** 后者曾经兼任过判据（只有新建/覆盖
 * 两档时它恰好等价），而「两处判据」的下一步必然是一处先改——症状是「框里说新建、
 * 落盘时把旧文件盖了」。所以现在 `existing` / `preview` 只是**内容**：`run` 那档
 * `preview` 是命令行、`existing` 是 null，界面靠 `kind` 决定摆哪一块，不是靠字符串
 * 空不空。
 *
 * **按钮画不画是唯一一个不照 `kind` 推的地方**，它照后端给的 `canGrant`（`Ask::grant`
 * 有没有值）。理由和上面那条一模一样，只是后果更重：这里推错的话，画出来的按钮
 * 点了**不会生效**（后端不记），用户学到的会是「这个框可以无脑点允许」。
 *
 * ## 框里显示的就是会落盘的那份，逐字节相同
 *
 * 后端给过来的 `preview` **不是摘要**，是真正会写下去的那份内容——`ask()` 和
 * `run()` 共用同一次计算（`deep/tools/fs_write.rs` 顶上那段讲了这个理由）。
 * 所以这里**一个字都不许截断、不许省略**：省掉中间几行「太长不好看」的话，
 * 用户点的那一下就是对着另一份东西点的——那正好是这个框唯一要防住的事。
 *
 * 因此这个组件不做任何长度判断：能发过来的就一定在 `WRITE_BYTES`（64 KB）以内，
 * 那个上限是后端那一个常量说了算。`max-h-64 overflow-auto` 是**滚动**，不是截断。
 *
 * 旧内容那一块**相反**：它本来就是「开头一段」（后端 `OVERWRITE_PEEK` 截的，
 * 截了的话末尾会自己写明还剩多少字），所以那块的注释里不许出现「全部」两个字。
 * 两块的措辞刻意不一样，就是因为这个。
 *
 * 跑命令那档的 `preview` 是命令行，**同样不截断**：后端那边参数总长超过
 * `CMD_ARGS_BYTES` 就直接拒了（不是截了给你看），所以到这儿的一定是完整的。
 *
 * ## 按钮的分别（用户 2026-10-21 定的放宽档位）
 *
 * - **允许这一次**：只放行这一次调用。
 * - **本轮都允许…**：放行范围由后端算（`RoundGrant` / `GrantKey`），按钮上的字也由
 *   后端给（`grantLabel`）——这里**不从 `kind` 拼文案**，否则「放行的是终端、按钮
 *   写着文件」这种分歧只会在点下去以后才暴露。范围分别是：文件改动共用一档；
 *   跑命令按程序名；终端按目录；界面按窗口；MCP 工具按工具名。都在**这一轮**里
 *   有效，换一轮（用户下一句）授权清零——它活在
 *   后端那一轮的确认器对象里，不落库。
 * - **本轮全部允许**：这一轮剩下的调用都不再问，包括终端和界面。后端置上
 *   `auto_approve`，下一句消息开头自动清零；用户也可以中途收回（状态栏那个徽标）。
 * - **拒绝**：什么都不做，而且回话里会明说「你没允许，所以没做」。
 *
 * 另有一档 **总是允许这个工具**（`canRemember`）：跨轮，规则写进 `mcp.json` 的
 * `permissions.allow`。它和「本轮都允许」是两回事——那个换一句话就没了，这个得去
 * 改文件才撤得掉，所以画不画由后端单独给（`Ask::persist`）。只有 MCP 工具有；
 * 本地动作（写文件/跑命令/终端/界面/扩展动作）**永远没有**。
 *
 * ## 关不掉（没有 ✕、点背景也不关）
 *
 * 别的对话框都能点背景关掉，这个不行：它对应的是一次**真的会动东西**的操作，
 * 而且后端正卡在等答复上。关掉框却没有答复，用户看到的就是「界面没反应了」。
 * 要脱身只能按 Esc —— 那等于**中断这一轮**（`App.tsx` 里那条 Esc 链最前面一档），
 * 后端会收到取消、按拒绝收场。这个区别是刻意的：关框 ≠ 拒绝，中断才是明确的动作。
 */
export function ConfirmDialog({
  kind,
  summary,
  preview,
  existing,
  canGrant,
  grantLabel,
  canRemember,
  onAnswer,
  source,
  escHint,
  elevated,
  compact,
}: {
  /** 这一档是哪个（见模块文档那张表）。九档的摆法全部照它分。 */
  kind: ToolAskKind;
  /** 后端算好的那一句：要写哪个文件（绝对路径）、新旧各多大多少行、会备份到哪儿 /
   *  要跑哪条命令、程序在哪、在哪个目录里跑。 */
  summary: string;
  /** 会写进去的全部内容，逐字节相同。**run 那档是逐字的命令行**，不是文件内容；
   *  **shell 那档是逐字的 PowerShell 命令**；`extension` 那档是这次真正会执行的
   *  东西；**`edit` 那档是替换成的新片段**（不是整份文件）。 */
  preview: string;
  /** 要覆盖的那个文件**现在**长什么样（开头一段）；**`edit` 那档是将被替换掉的
   *  旧片段**（逐字）；其余各档都是 `null`。 */
  existing: string | null;
  /** 「本轮都允许」那个按钮画不画。**后端说了算**（`Ask::grant`），理由见模块文档。 */
  canGrant: boolean;
  /** 那个按钮上写什么（后端 `RoundGrant::label`）。直接显示，不按 `kind` 自己拼。 */
  grantLabel: string | null;
  /** 「总是允许这个工具」那个按钮画不画。**后端说了算**（`Ask::persist`）：
   *  点了之后规则写进 `mcp.json`，跨轮生效，只能改文件撤掉。 */
  canRemember: boolean;
  onAnswer: (v: Verdict) => void;
  /** 这条请求来自哪个内嵌工具（只用于扩展确认框，显示在标题下面）。 */
  source?: string | null;
  /** 右上角的 Esc 提示；默认是聊天确认那句「中断这一轮」。 */
  escHint?: string;
  /** 扩展确认框要盖在聊天确认框之上（`z-[60]`），但同一时刻只会显示一个。 */
  elevated?: boolean;
  /**
   * 小对话浮窗里的紧凑版（用户 2026-12-21 定）：浮窗最小只有 300×360，
   * 主窗口那套 680px 卡片 + 64 高预览块在这里会撑爆。宽度跟随浮窗、内边距收小、
   * 预览块压矮（仍可滚动，不截断内容）、底部说明和按钮改成纵向排列并允许换行。
   */
  compact?: boolean;
}) {
  // 字节数按 UTF-8 算——那才是后端 `WRITE_BYTES` 量到的那个数。
  // 用 `preview.length`（UTF-16 码元）的话，一段中文会显示成上限的三分之一，
  // 用户据此判断「还早着呢」，而真正落盘的是另一个大小。
  const bytes = new TextEncoder().encode(preview).length;

  const overwrite = kind === "overwrite";
  // 精确替换：只改文件里的一段。`existing` 是旧片段、`preview` 是新片段，
  // 两者都**不是整份文件**——所以它不能走下面 `writes` 那一套「全部内容」的说辞。
  const edit = kind === "edit";
  const run = kind === "run";
  // 终端兜底：一条 PowerShell 命令。比 run 更宽——工作目录只是起点，不是沙箱。
  // 有按目录的本轮放行，没有「总是允许」（按钮由后端给，见 canGrant/grantLabel）。
  const shell = kind === "shell";
  // 外部 MCP 工具：参数由后端整理成给人看的样子（`McpTool::ask` 的 `preview`），
  // 这里同样不截断——它就是要交给服务器的那些参数，少显示一个字符，
  // 用户点的就不是同一份东西了。
  const mcp = kind === "mcp";
  // 操作一个正在运行的应用：窗口/控件按精确条件匹配，可按窗口本轮放行，无持久放行。
  const ui = kind === "ui";
  // 扩展动作：写文件和 HTTP 每次都问，没有本轮/持久放行。`existing` 只有在
  // 覆盖文件时才有值；HTTP 的发布内容在 `preview` 里。
  const extension = kind === "extension";
  // 图像/视频/配音生成：默认会问，`preview` 是要发送的完整提示词或文本；
  // 完全权限/本轮全部允许照常跳过。
  const media = kind === "media";
  // 「写的那两档」= 会摆一份文件内容的两档。`overwrite` 要多摆一块旧的，
  // 所以这个判断解不出 `overwrite` 那一半，只用来说明「有没有内容块」。
  const writes = kind === "create" || overwrite;

  const title = media
    ? "它想生成一张图片 / 一段视频 / 一段配音"
    : extension
    ? "一个扩展想动文件或联网"
    : mcp
      ? "它想调用一个外部工具"
      : ui
        ? "它想操作一个正在运行的应用"
        : run
          ? "它想运行一条命令"
          : shell
            ? "它想用终端执行一条命令"
            : edit
              ? "它想修改一个文件"
              : overwrite
                ? "它想改掉一个已有的文件"
                : "它想写一个新文件";

  const boxH = compact ? "max-h-32" : "max-h-64";
  const oldH = compact ? "max-h-24" : "max-h-40";

  return (
    // z-50：比设置面板（z-40）高一层。确认框可能在设置开着的时候弹出来
    // （用户一边改设置一边让它写东西），被压在下面的话后端会一直等。
    <div
      className={`dialog-backdrop fixed inset-0 flex items-center justify-center ${
        compact ? "p-2" : "p-8"
      } ${elevated ? "z-[60]" : "z-50"}`}
    >
      <div
        className={`dialog-card flex max-h-full flex-col overflow-hidden rounded-lg border border-accent/40 bg-canvas shadow-2xl ${
          compact ? "w-full" : "w-[680px]"
        }`}
      >
        <div
          className={`flex shrink-0 items-center justify-between border-b border-line ${
            compact ? "flex-wrap gap-x-2 gap-y-0.5 px-3 py-2" : "px-4 py-3"
          }`}
        >
          <span className="font-semibold">{title}</span>
          {/* 没有 ✕：见模块文档「关不掉」那节 */}
          <span className="shrink-0 text-[11px] text-muted">
            {escHint ?? "按 esc 可以中断这一轮"}
          </span>
        </div>

        <div
          className={`min-h-0 flex-1 overflow-y-auto ${
            compact ? "px-3 py-2.5" : "p-4"
          }`}
        >
          {source && (
            <div className="mb-2 text-[12px] leading-relaxed text-muted">
              来自「{source}」
            </div>
          )}
          {/* 这一句来自后端，不是前端拼的：路径和大小是它真正要执行的那一次计算的产物。
              前端另拼一份「要写 X」就有两处判据了，而分歧的后果是「框里说的是一个文件、
              落盘的是另一个」。 */}
          <div className="selectable rounded border border-line bg-panel px-2.5 py-1.5 font-mono text-[12px] leading-relaxed">
            {summary}
          </div>

          {/* 跑命令那一档：摆的是**命令行本身**（后端 `Ask::preview`），逐字相同。
              它和上面那块摘要不是重复的：摘要里是「程序解析到了哪个绝对路径、在哪个
              目录里跑」，这块是「参数到底是什么」——用户要判断的正是后者有没有夹带
              别的东西，而前者是他判断「这个 exe 是不是真的 cargo」的依据。
              这块同样不许截断：后端那边参数总长超上限**直接拒**（不是截了给你看），
              所以到这儿的一定是完整的。 */}
          {run && (
            <>
              <div className="mt-3 mb-1 text-[12px] leading-relaxed text-muted">
                下面这一行就是会<strong className="text-ink">逐字执行</strong>的命令。
                它不经过 cmd / PowerShell，所以管道、重定向、<code>&amp;&amp;</code>
                这些一个都不认（真想拼的话会被当成普通参数传给程序）。一次调用就是
                一条命令：这一次跑完，下一次不记得这次的目录。
              </div>
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}

          {/* ── 终端那一档 ──
              摆的是模型写的那一条 PowerShell 命令（后端 `Ask::preview`），逐字相同。
              固定包装（UTF-8、退出码）由后端代码写死，不在这里摆——用户要判断的是
              模型写的那条。这里必须说清两件事：它什么都能做（默认每一条都问，
              但可以按目录本轮放行），以及工作目录只是起点、不是沙箱（不能让人
              以为它还受工作目录限制）。 */}
          {shell && (
            <>
              <div className="mt-3 mb-1 text-[12px] leading-relaxed text-muted">
                下面这一条会交给 <strong className="text-ink">PowerShell</strong> 执行。
                终端是结构化工具做不到的事的兜底：删文件、移动 / 改名、装 / 卸程序、
                改系统设置、管道和重定向都能做。正因为
                <strong className="text-ink">它什么都能做</strong>，所以默认
                <strong className="text-ink">每一条命令都会重新问你</strong>；
                你可以点「{grantLabel ?? "本轮都允许这个目录里的终端命令"}」把这一轮
                同一个目录里的命令放行，但<strong className="text-ink">没有「总是允许」</strong>。
                <br />
                注意：<strong className="text-ink">工作目录只是起点，不是沙箱</strong>
                ——命令可以 <code>Set-Location</code> 或直接用绝对路径去任何地方。
              </div>
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}

          {/* ── 外部 MCP 工具那一档 ──
              它和上面三档有本质区别：真正动手的是**另一个进程或另一台服务器**，
              Kivai 只能把参数交过去。所以这里不摆「会写什么文件、会跑什么程序」，
              摆的是**这次调用要交给它的参数**（后端 `McpTool::ask` 格式化好的），
              并明说两种放行分别是什么。
              参数块同样不截断：它是这次调用唯一能让人判断的东西。 */}
          {mcp && (
            <>
              <div className="mt-3 mb-1 text-[12px] leading-relaxed text-muted">
                这个工具来自一台外部 <strong className="text-ink">MCP 服务器</strong>，
                不是 Kivai 自带的。参数会原样交给它，它拿这些参数做什么
                （碰不碰文件、发不发网络请求）由那台服务器决定，Kivai 这边管不着。
                默认<strong className="text-ink">第一次调用会问你</strong>。点
                「{grantLabel ?? "本轮都允许这个工具"}」只放行这一轮；信得过这一个工具的话，
                可以点「总是允许这个工具」：那条规则会写进 MCP 配置文件，以后不再问——
                两种都只放行<strong className="text-ink">这一个</strong>工具，换个工具照问。
              </div>
              <div className="mb-1 text-[11px] text-muted">这次要交给它的参数：</div>
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}

          {/* ── 操作界面那一档 ──
              摆的是目标窗口/控件的**精确条件**、动作，以及这次要输入的值/按键
              （后端 `Act::brief_of` 算好的，不截断）。执行时会用同一套条件重新
              解析；找不到或找到多个就失败，不会替换成别的控件。这里必须说清
              「默认第一次问、可按窗口本轮放行、没有持久放行」。 */}
          {ui && (
            <>
              <div className="mt-3 mb-1 text-[12px] leading-relaxed text-muted">
                这是通过 Windows <strong className="text-ink">UI Automation</strong>
                操作一个已经在运行的应用。窗口标题和控件条件都是
                <strong className="text-ink">逐字一致</strong>匹配（大小写不敏感）；
                执行时会用下面这同一套条件重新找，找不到或找到多个就失败，
                <strong className="text-ink">不会换成别的控件</strong>。
                会动界面的动作默认<strong className="text-ink">第一次会问你</strong>；
                点「{grantLabel ?? "本轮都允许操作这个窗口"}」之后这一轮同一个窗口
                不再问，<strong className="text-ink">没有「总是允许」</strong>
                （窗口关掉后同一个标题可能属于另一个进程）。聚焦窗口和只读的
                列窗口 / 列控件 / 等待不会弹这个框。
              </div>
              <div className="mb-1 text-[11px] text-muted">
                这次要做的动作和目标（逐字）：
              </div>
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}

          {/* ── 扩展动作那一档 ──
              写文件时 `preview` 是要落盘的整份内容；HTTP 时是方法/URL/请求头和
              请求体（后端 `ExtensionAction::ask` 算好的）。两种都**没有**本轮或
              持久放行：扩展清单不是用户当场写的，按范围放行等于把声明式那层保证放开。 */}
          {extension && (
            <>
              <div className="mt-3 mb-1 text-[12px] leading-relaxed text-muted">
                这个动作来自一个<strong className="text-ink">扩展</strong>的声明，
                不是 Kivai 自带的工具。路径只能落在当前工作目录/项目目录里，
                HTTP 只允许 https 或本机回环地址。写文件和联网动作
                <strong className="text-ink">每一次都会问你</strong>，没有「本轮都允许」
                或「总是允许」——扩展的任何副作用都要经过这一下。
              </div>
              <div className="mb-1 text-[11px] text-muted">
                下面是这次要写入的内容 / 要发出的请求：
              </div>
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}

          {/* ── 媒体生成那一档 ──
              `preview` 是**完整提示词**（后端限过长度，到这儿不截断），摘要里是
              服务商/模型/尺寸或时长/是否带参考图。默认会问；完全权限和上一轮点过的
              「本轮全部允许」会和别的档一样跳过它，所以这里**照常**画「本轮全部允许」。 */}
          {media && (
            <>
              <div className="mt-3 mb-1 text-[12px] leading-relaxed text-muted">
                这次会调用<strong className="text-ink">外部的图像/视频/配音模型</strong>
                （服务商和模型见上面那块），可能消耗额度；视频通常要跑几分钟。
                生成结果会直接显示在聊天里，模型自己看不到产物本身。
                <br />
                这是<strong className="text-ink">一次外部、花钱的调用</strong>，
                默认会先问你；如果已经开了「完全权限」或刚点过「本轮全部允许」，
                就不会再弹这个框。
              </div>
              <div className="mb-1 text-[11px] text-muted">这次要发送的完整内容：</div>
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}

          {/* ── 精确替换那一档 ──
              两块都要摆：旧片段是**将被替换掉的那段原文**（后端 `EditFile::ask`
              算的，逐字、不截断），新片段就是替换进去的那份。只给新的，用户判断
              不了这次到底动了什么；只给旧的，他不知道要变成什么。文件其余部分
              不动，这一点必须写明——否则用户会以为这是一次整份覆盖。 */}
          {edit && (
            <>
              <div className="mt-3 mb-1 text-[12px] text-muted">
                下面这段文字会被<strong className="text-ink">替换掉</strong>
                （文件其余部分一个字不动）：
              </div>
              <pre className={`selectable ${oldH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed text-muted`}>
                {existing ?? ""}
              </pre>
              <div className="mt-3 mb-1 text-[12px] text-muted">
                替换成下面这段（{bytes} 字节）——和最终写进文件里的逐字节相同，没有任何省略：
              </div>
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}

          {/* ── 旧的那一份（只有覆盖才有）──
              摆出来是为了让「改掉什么」看得见：只给新内容的话，用户是在没有上下文
              的情况下点允许。灰一点、矮一点，是因为它是要**没的**那一份，视觉上不能
              和下面那块「要来的」抢位置。
              里面写 `existing ?? ""`（而不是靠 `existing !== null` 再包一层 if）：
              判据只有 `kind` 一处，后端说覆盖就必须摆这一块——真出现「说覆盖却没给
              旧内容」的话，摆一个空的块子是显眼的，比悄悄少一块好查。 */}
          {(overwrite || (extension && existing !== null)) && (
            <>
              <div className="mt-3 mb-1 text-[12px] text-muted">
                这个文件现在是这样（长文件只显示开头一段），下面那份会
                <strong className="text-ink">整份盖掉它</strong>——不是插进去：
              </div>
              <pre className={`selectable ${oldH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed text-muted`}>
                {existing ?? ""}
              </pre>
            </>
          )}

          {writes && (
            <>
              <div className="mt-3 mb-1 text-[12px] text-muted">
                {overwrite
                  ? `下面这份会整份写进去（${bytes} 字节）——和实际落盘的逐字节相同，没有任何省略。写之前旧内容会自动备份一份。看清楚了再点。`
                  : `下面就是会写进去的全部内容（${bytes} 字节）——和实际落盘的逐字节相同，没有任何省略。看清楚了再点。`}
              </div>
              {/* 不截断、不省略（见模块文档第二段）。空内容也会显示成一个空框，
                  这是对的：清空一个文件是个明确动作，用户得看见那个「空」。 */}
              <pre className={`selectable ${boxH} overflow-auto whitespace-pre-wrap break-words rounded border border-line bg-tool px-2.5 py-2 font-mono text-[12px] leading-relaxed`}>
                {preview}
              </pre>
            </>
          )}
        </div>

        <div
          className={`flex shrink-0 border-t border-line ${
            compact
              ? "flex-col items-stretch gap-2 px-3 py-2"
              : "items-center justify-between gap-3 px-4 py-3"
          }`}
        >
          <span className="text-[11px] leading-relaxed text-muted">
            {mcp
              ? "拒绝的话这次调用不会发出去——那台服务器收不到任何东西，模型会知道你拒绝了。它也不会重试这个工具。"
              : run
                ? "拒绝的话这条命令不会运行——一个进程都不会起，也不会留下任何东西。它也不会重试这个动作。"
                : shell
                  ? "拒绝的话这条终端命令不会运行——一个进程都不会起，也不会留下任何东西。它也不会重试这个动作。"
                  : ui
                    ? "拒绝的话它不会碰那个窗口，也不会发送按键——应用里什么都不会变。它也不会重试这个动作。"
                    : media
                      ? "拒绝的话这次不会发给图像/视频/配音模型：不消耗额度，也不会生成任何东西。它不会自己重试。"
                      : extension
                      ? "拒绝的话这个扩展动作不会执行：文件不会变，HTTP 请求也不会发出去。它不会重试这一次。"
                      : edit || overwrite
                      ? "拒绝的话那个文件一个字都不会变（也不会做备份），它也不会重试这个动作。"
                      : "拒绝的话磁盘上不会多出任何东西，它也不会重试这个动作。"}
          </span>

          <div
            className={`flex gap-2 ${
              compact ? "flex-wrap justify-end gap-1.5" : "shrink-0"
            }`}
          >
            {/* 拒绝放最左边、而且不抢眼：这几个按钮点错的代价不对称——
                误点「允许」是多了一个文件（或者屏幕上多了一个程序），
                误点「拒绝」只是这一次没做成（它会自己说明）。 */}
            <button
              onClick={() => onAnswer("deny")}
              className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] text-muted hover:border-danger hover:text-danger"
            >
              拒绝
            </button>
            {/* 「本轮全部允许」：这一轮剩下的调用都不再问，比旁边那个宽得多。
                单独放、样式最轻，免得它看起来和「本轮都允许这一个范围」一样重。
                点完之后状态栏会一直挂着徽标，用户可以随时收回。
                扩展那档**不画**：v1 的扩展动作没有本轮/持久放行。 */}
            {!extension && (
              <button
                onClick={() => onAnswer("allowAllRound")}
                className="cursor-pointer rounded border border-dashed border-line px-2.5 py-1 text-[12px] text-muted hover:border-danger hover:text-danger"
                data-tip="这一轮剩下的工具调用都不再问，包括终端和界面操作。下一句消息开始时自动清零；状态栏会显示标记，可以随时收回。"
              >
                本轮全部允许
              </button>
            )}
            {/* 「本轮都允许…」画不画**照后端给的 `canGrant`**，不从 `kind` 推（见模块
                文档）。推的话两处判据就有分家的一天，而那一天的症状是「按钮在这儿、
                点了没用」——用户从中学到的是「这个框可以无脑点允许」，那比少一个按钮
                糟得多。`grant: None` 的那类工具就是 `canGrant === false`（每次都要问）。
                按钮上的字也照后端给的 `grantLabel`，不按 `kind` 拼。 */}
            {canGrant && (
              <button
                onClick={() => onAnswer("allowRound")}
                className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent"
                data-tip="只放行这个范围，这一轮里同类动作不再问。换一句话重新问时授权清零。"
              >
                {grantLabel ?? "本轮都允许这类"}
              </button>
            )}
            {/* 「总是允许这个工具」画不画**照后端给的 `canRemember`**（`Ask::persist`），
                同样不从 `kind` 推。它比旁边的按钮都重：点了之后**跨轮**生效，
                要撤得去改 `mcp.json`，所以文案里把这条说清楚，别让它像个普通按钮。 */}
            {canRemember && (
              <button
                onClick={() => onAnswer("allowAlways")}
                className="cursor-pointer rounded border border-line px-2.5 py-1 text-[12px] hover:border-accent hover:text-accent"
                data-tip="规则会写进 MCP 配置文件的 permissions.allow，以后不再问这一个工具；要撤销就删掉那一行。"
              >
                总是允许这个工具
              </button>
            )}
            <button
              onClick={() => onAnswer("allow")}
              className="cursor-pointer rounded border border-accent bg-accent-soft px-2.5 py-1 text-[12px] text-accent hover:opacity-80"
            >
              {media
                ? "允许生成"
                : ui
                ? "允许操作"
                : run || shell
                  ? "允许运行"
                  : "允许这一次"}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
