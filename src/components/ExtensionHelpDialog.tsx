import { PanelHelpDialog } from "./PanelHelpDialog";

/**
 * 扩展面板标题旁「?」打开的说明。
 *
 * 这里只回答两组区别，不复制 docs/extension-format.md 的全部规则：
 *
 * - **类型**：工具（有界面） / 插件（没有界面、只有开关）；
 * - **来源**：开元（Kivai 自带、内置、只读） / 自建（用户或模型写的、可管理）。
 *
 * 两个轴是正交的，所以不能把「扩展工具」再当成来源分类——那正是以前
 * 一词两义、让用户把开元工具误认为「不是扩展」的原因（用户 2026-10-30 定）。
 *
 * 外面那层弹框（portal、Esc 捕获、尺寸）在 `PanelHelpDialog` 里，和产出/记忆
 * 说明共用；这里只有内容。
 */
export function ExtensionHelpDialog({ onClose }: { onClose: () => void }) {
  return (
    <PanelHelpDialog title="扩展说明" onClose={onClose}>
      <section>
        <p>
          扩展是给 Kivai 增加能力的包。每个包在 <Code>extension.json</Code> 里用{" "}
          <Code>kind</Code> 声明自己是「工具」还是「插件」；面板按这个分两个页签。
          扩展属于深度 AI 功能。
        </p>
      </section>

      <section>
        <h3 className="mb-2 text-[13px] font-semibold text-ink">工具 / 插件</h3>
        <Table
          head={["", "工具", "插件"]}
          rows={[
            ["界面", "有：独立窗口，或内嵌在主窗口", "没有"],
            ["怎么用", "双击卡片打开", "面板里的开关打开/关闭"],
            [
              "动作给谁",
              "看作者声明：可以只给界面、只给 AI，或两者都给；默认要界面打开才给 AI",
              "只给 AI；开关打开后下一轮进工具表",
            ],
            ["标题栏", "可以加", "不能加"],
            [
              "适合",
              "需要你看着、点着操作的事（终端、浏览器、画板、配置窗口）",
              "在背后替 AI 做事（查天气、启动本地 MCP 服务器、放行某类确认）",
            ],
          ]}
        />
        <p className="mt-2 text-[11px] text-muted">
          动作 = 扩展提供给界面或 AI 的一项操作（读文件、写文件、联网、转发原生工具等）。
          工具也可以由作者把某些动作设成后台动作，所以不是「工具只给用户、插件只给 AI」。
          有些插件一个动作都不声明：要么打开一条宿主能力（比如放行某类确认），要么声明一台本地
          MCP 服务器。这类 MCP 插件没有界面，也不产生动作，开关只决定下一轮是否启动那台服务器。
        </p>
      </section>

      <section>
        <h3 className="mb-2 text-[13px] font-semibold text-ink">MCP 服务器</h3>
        <p className="mb-2 text-muted">
          本地服务器一律做成插件：一张卡一台服务器，卡片上的开关决定下一轮是否启动它。
          随程序发布的内置 MCP 插件在「开元插件 → MCP」（当前没有），用户装的固定在
          「自建插件 → MCP（自建）」。
        </p>
        <ul className="list-disc space-y-1 pl-5 text-muted">
          <li>
            「MCP（自建）」是固定模块：不能改名、删除或排序；卡片钉在里面不能拖出，
            别的卡片也拖不进去。装 MCP 插件用模块行上的「··· → 添加 MCP 插件」，它只收清单里声明了{" "}
            <Code>mcp</Code> 块（且 <Code>actions</Code> 为空）的包，装好自动钉进来。
          </li>
          <li>
            远端服务器在「开元工具 → MCP 配置」窗口里添加、编辑、删除、测试，只收
            Streamable HTTP，写进 <Code>mcp.json</Code>。文件里遗留的本地 stdio 行仍会显示、
            可测试和删除，但不在窗口里编辑。
          </li>
          <li>
            窗口里的远端服务器每台都有启停开关；本地服务器的开关在插件卡上。
          </li>
          <li>
            深度AI 开着时，输入框「＋ → 添加 → MCP 提示词」会先列出已启用的
            服务器；点开某台才去读它的提示词。选中后文本填进输入框，可以改完再发；不会自动发送。
          </li>
        </ul>
      </section>

      <section>
        <h3 className="mb-2 text-[13px] font-semibold text-ink">
          开元（内置）/ 自建（用户）
        </h3>
        <p className="mb-2 text-muted">两个页签里都分这两类：</p>
        <Table
          head={["", "开元", "自建"]}
          rows={[
            ["从哪来", "随 Kivai 安装，在安装目录", "全局扩展目录（所有项目共用），或从外部关联"],
            [
              "能不能改",
              "只读：不能新增、移动、改名、排序，没有移除入口；模块归属由发布方决定",
              "可以新增、移动、改名模块、排序、移除；「MCP（自建）」是固定模块例外",
            ],
            ["移除", "没有移除入口", "只解除关联，不删磁盘文件"],
            [
              "默认状态",
              "插件可能默认开；工具不会自动打开",
              "插件默认关；工具不会自动打开",
            ],
            ["能力与确认", "同一套", "同一套"],
          ]}
        />
        <p className="mt-2 text-[11px] text-muted">
          开元不是更高级、更可信，自建也不是二等公民。两者用同一份清单格式、同一张能力表、
          同一套授权和确认；能力第一次使用要你逐项授权，清单改动后旧授权作废。
          区别只有来源和能不能改。
        </p>
      </section>

      <section className="border-t border-line/60 pt-4">
        <h3 className="mb-1.5 text-[13px] font-semibold text-ink">怎么选</h3>
        <ul className="list-disc space-y-1 pl-5 text-muted">
          <li>需要窗口或界面 → 工具。</li>
          <li>只要在背后替 AI 多做一件事 → 插件。</li>
          <li>
            要接本地 MCP 服务器 → 插件，在清单里声明 <Code>mcp</Code> 块；要接远端
            MCP 服务器 → 在「开元工具 → MCP 配置」里添加。
          </li>
          <li>
            也可以让 Kivai 写：<Code>/et</Code> 写工具，<Code>/ep</Code> 写插件（都会装进
            全局扩展目录，所有项目共用，落在「自建」里）。
          </li>
        </ul>
      </section>
    </PanelHelpDialog>
  );
}

function Table({ head, rows }: { head: string[]; rows: string[][] }) {
  return (
    <table className="w-full border-collapse text-left text-[11.5px]">
      <thead>
        <tr className="text-muted">
          {head.map((cell, i) => (
            <th
              key={i}
              className={`border-b border-line/60 py-1.5 pr-2 font-medium ${
                i === 0 ? "w-20" : ""
              }`}
            >
              {cell}
            </th>
          ))}
        </tr>
      </thead>
      <tbody>
        {rows.map((row) => (
          <tr key={row[0]} className="align-top">
            <th
              scope="row"
              className="border-b border-line/40 py-1.5 pr-2 font-normal text-muted"
            >
              {row[0]}
            </th>
            <td className="border-b border-line/40 py-1.5 pr-2 text-ink">{row[1]}</td>
            <td className="border-b border-line/40 py-1.5 text-ink">{row[2]}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function Code({ children }: { children: React.ReactNode }) {
  return (
    <code className="rounded bg-panel px-1 py-0.5 font-mono text-[11px] text-ink">
      {children}
    </code>
  );
}
