import type { SVGProps } from "react";

/**
 * 项目区用的小图标。
 *
 * 不引图标库：这里只需要十来个 16px 的线性图标，多一个依赖不值得。统一 24×24
 * 视框、描边 `currentColor`，大小由调用方的 `className` 决定（默认 14px）。
 */
function Svg({ className, children, ...rest }: SVGProps<SVGSVGElement>) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.8}
      strokeLinecap="round"
      strokeLinejoin="round"
      className={className ?? "h-3.5 w-3.5"}
      aria-hidden="true"
      {...rest}
    >
      {children}
    </svg>
  );
}

type IconProps = { className?: string };

export function ChevronRight(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m9 6 6 6-6 6" />
    </Svg>
  );
}

export function ChevronDown(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m6 9 6 6 6-6" />
    </Svg>
  );
}

/** 话筒：语音输入的入口，挨着发送按钮。 */
export function MicIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="9" y="3" width="6" height="11" rx="3" />
      <path d="M5 11a7 7 0 0 0 14 0" />
      <path d="M12 18v3" />
      <path d="M9 21h6" />
    </Svg>
  );
}

export function ChevronLeft(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m15 6-6 6 6 6" />
    </Svg>
  );
}

/**
 * 项目行的展开标记：实心三角。
 *
 * 和上面的 `Chevron*` 分开用：那些是分区标题（「项目」「工具进程」）的常驻标记，
 * 这两个是项目行里**只在鼠标移入时才出现**的状态标记（用户 2026-10-27 定的）。
 * 实心比细线条在 10px 下更结实，一眼能看出这一行可以展开。
 */
export function TriangleRight(props: IconProps) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="currentColor"
      className={props.className ?? "h-3.5 w-3.5"}
      aria-hidden="true"
    >
      <path d="M8.5 5.5 18 12 8.5 18.5Z" />
    </svg>
  );
}

export function TriangleDown(props: IconProps) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="currentColor"
      className={props.className ?? "h-3.5 w-3.5"}
      aria-hidden="true"
    >
      <path d="M5.5 8 18.5 8 12 17Z" />
    </svg>
  );
}

export function SunIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="12" r="4" />
      <path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" />
    </Svg>
  );
}

export function MoonIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M21 12.8A8.5 8.5 0 1 1 11.2 3a6.6 6.6 0 0 0 9.8 9.8Z" />
    </Svg>
  );
}

/** 「跟随系统」：一块显示器。设置页外观三选一里用它。 */
export function MonitorIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3" y="4" width="18" height="12" rx="2" />
      <path d="M8 20h8M12 16v4" />
    </Svg>
  );
}

/**
 * 「AI模型」：芯片 + 中间一颗小星。
 *
 * 原来借用的是对话气泡（`MessageIcon`），和「通用设置」「深度设置」放在一起
 * 像是又把「对话」写了一遍；芯片能直接读出「模型/算力」，中间那颗星负责把
 * 它和普通硬件图标区分开（用户 2026-10-28 要求重画）。
 */
export function AiModelIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="6" y="6" width="12" height="12" rx="2.5" />
      <path d="M9 3v3M15 3v3M9 18v3M15 18v3M3 9h3M3 15h3M18 9h3M18 15h3" />
      <path d="m12 9.2.8 2 2 .8-2 .8-.8 2-.8-2-2-.8 2-.8Z" />
    </Svg>
  );
}

/**
 * 「深度设置」：一级一级往下走的台阶。
 *
 * 一开始画的是三层叠片，和扩展面板里模块的 `ModuleIcon` 几乎是同一个形状
 * （用户 2026-10-28 一眼看出来）。改用台阶：同样表达「层层深入」，但轮廓
 * 是折线、没有叠层，和模块图标不会再撞脸。
 */
export function DepthIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M4 8h4v4h4v4h4v4h4" />
    </Svg>
  );
}

export function GearIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="12" r="3" />
      <path d="M19.4 15a1.7 1.7 0 0 0 .3 1.9l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.9-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.9.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.9 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.9l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.9.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.9-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.9V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1Z" />
    </Svg>
  );
}

export function ArrowUpIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 19V5M6 11l6-6 6 6" />
    </Svg>
  );
}

/** 生成中顶替发送箭头的停止图标：实心圆角方块。 */
export function StopIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="6" y="6" width="12" height="12" rx="2" fill="currentColor" stroke="none" />
    </Svg>
  );
}

/** 「上一视图 / 下一视图」：标题栏上的横向箭头，和浏览器的前进后退同形。 */
export function ArrowLeftIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M19 12H5M11 6l-6 6 6 6" />
    </Svg>
  );
}

export function ArrowRightIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M5 12h14M13 6l6 6-6 6" />
    </Svg>
  );
}

export function ArrowDownIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 5v14M6 13l6 6 6-6" />
    </Svg>
  );
}

/**
 * 侧边栏开关。收起和展开都用这同一个图标（用户 2026-10-22 定的）：
 * 图标一变，人就得先确认「现在是收着还是开着」，而形状不变、只换 tooltip
 * 时，它读起来始终是「这扇门」。
 */
export function PanelLeftIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3.5" y="4" width="17" height="16" rx="2" />
      <path d="M9.5 4v16" />
    </Svg>
  );
}

/**
 * 工具栏上的「项目与会话」：用户 2026-11-12 给的 `XMHH.svg`（方框里三根柱状）。
 *
 * 原图是 1024 视框的实心路径，四周留了 112 的空白；按 24 视框重算后把空白裁掉，
 * 让方块和其余图标一样占 2–22 这 20 个单位，否则在 16px 的按钮里会显得又小又空。
 * 只填不描：原图的线宽已经画进路径里，再描一圈会把镂空挤没。
 */
const XMHH_1024 =
  "M280 752h80c4.4 0 8-3.6 8-8V280c0-4.4-3.6-8-8-8h-80c-4.4 0-8 3.6-8 8v464c0 4.4 3.6 8 8 8m192-280h80c4.4 0 8-3.6 8-8V280c0-4.4-3.6-8-8-8h-80c-4.4 0-8 3.6-8 8v184c0 4.4 3.6 8 8 8m192 72h80c4.4 0 8-3.6 8-8V280c0-4.4-3.6-8-8-8h-80c-4.4 0-8 3.6-8 8v256c0 4.4 3.6 8 8 8m216-432H144c-17.7 0-32 14.3-32 32v736c0 17.7 14.3 32 32 32h736c17.7 0 32-14.3 32-32V144c0-17.7-14.3-32-32-32m-40 728H184V184h656z";

export function ProjectSessionsIcon(props: IconProps) {
  return (
    <Svg {...props} fill="currentColor" stroke="none">
      <g transform="translate(-0.8 -0.8) scale(0.025)">
        <path d={XMHH_1024} />
      </g>
    </Svg>
  );
}

/**
 * 「子 Agent」：一个主节点向下连两个子节点。
 *
 * 不用机器人头像——14px 下五官会糊成一团，而且和「扩展」的四格、
 * 「记忆」的卡片拉不开距离。三个圆点 + 连线表达「主对话派生出的分身」，
 * 和 Supervisor / Multi-Agent 的语义正好对上。
 */
export function SubagentsIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="5" r="2.5" />
      <circle cx="5.5" cy="18.5" r="2.5" />
      <circle cx="18.5" cy="18.5" r="2.5" />
      <path d="M12 7.5v3" />
      <path d="M10.6 12.2 7 16.2" />
      <path d="M13.4 12.2 17 16.2" />
    </Svg>
  );
}

/**
 * 「技能」：学士帽。技能是学来的资料，不是工具。
 *
 * 帽檐和帽身按 2–22 这 20 个单位画满，和「项目与会话」「子 Agent」在同一颗
 * 按钮里视觉大小一致；原来的版本只有 4–18，上下各空一截，看着比邻居小一号。
 */
export function SkillsIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3.3 2 8.3l10 5 10-5z" />
      <path d="M6.2 10.9v4.8c0 2 2.6 3.6 5.8 3.6s5.8-1.6 5.8-3.6v-4.8" />
      <path d="M22 8.3v6.4" />
    </Svg>
  );
}

/** 技能导入：箭头落进托盘，和「打开文件夹」那种图标区分开。 */
export function SkillImportIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3.5v9" />
      <path d="m8 8.8 4 4 4-4" />
      <path d="M5 15v2.3A2.7 2.7 0 0 0 7.7 20h8.6a2.7 2.7 0 0 0 2.7-2.7V15" />
    </Svg>
  );
}

/** 「清空已完成」：扫帚。斜柄 + 张开的刷头，16px 下也能看出是扫东西。 */
export function BroomIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M20.5 3.5 13.5 10.5" />
      <path d="M12.4 9.4 14.6 11.6 9.3 19 5 14.7z" />
      <path d="M13.5 10.5 7.1 16.9" />
    </Svg>
  );
}

/** 「激活」：钥匙。深度设置标题行用它代替原来的总开关。 */
export function KeyIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="8" cy="12" r="3.4" />
      <path d="M11.4 12H21" />
      <path d="M17 12v3" />
      <path d="M20 12v4" />
    </Svg>
  );
}

/** 「取消激活」：带斜杠的钥匙。线和 `KeyIcon` 完全一样，只多一道斜杠。 */
export function KeyOffIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="8" cy="12" r="3.4" />
      <path d="M11.4 12H21" />
      <path d="M17 12v3" />
      <path d="M20 12v4" />
      <path d="M5 20 20 4.5" />
    </Svg>
  );
}

/** 「任务看板」：三列卡片的总览。放在计划条右端，点开右侧看板。 */
export function TaskBoardIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3" y="4.5" width="18" height="15" rx="2" />
      <path d="M9 4.5v15" />
      <path d="M15 4.5v15" />
      <path d="M5.5 8h1.5" />
      <path d="M11.5 8h1.5" />
      <path d="M17.5 8h1.5" />
    </Svg>
  );
}

/**
 * 右侧面板的「收起」：和左边的 `PanelLeftIcon` 镜像。
 *
 * 右侧面板收起后不会再出现「展开」入口（和原来的关闭按钮一样），所以这枚
 * 图标只表达「把这栏收回去」，不承担开关状态（用户 2026-10-27 定的）。
 */
export function PanelRightIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3.5" y="4" width="17" height="16" rx="2" />
      <path d="M14.5 4v16" />
    </Svg>
  );
}

/** 窗口按钮：最小化、最大化、还原、关闭。和系统标题栏一样细。 */
export function MinimizeIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M5 12h14" />
    </Svg>
  );
}

export function MaximizeIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="5.5" y="5.5" width="13" height="13" rx="1" />
    </Svg>
  );
}

export function RestoreIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="8" y="8" width="11" height="11" rx="1" />
      <path d="M5 16V6a1 1 0 0 1 1-1h10" />
    </Svg>
  );
}

/** 「意见反馈」：一个对话气泡。 */
export function MessageIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2Z" />
    </Svg>
  );
}

/** 工具没有图标时的默认图标：一把扳手。 */
export function ToolDefaultIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.8-3.8a6 6 0 0 1-7.9 7.9l-6.9 6.9a2.1 2.1 0 0 1-3-3l6.9-6.9a6 6 0 0 1 7.9-7.9l-3.8 3.8Z" />
    </Svg>
  );
}

/** 插件没有图标时的默认图标：一个插头。 */
export function PluginDefaultIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M9 8V2M15 8V2" />
      <path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z" />
      <path d="M12 17v5" />
    </Svg>
  );
}

/** 「关于」：圆圈里的 i。 */
export function InfoIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="12" r="9" />
      <path d="M12 11v5" />
      <path d="M12 8h.01" />
    </Svg>
  );
}

/**
 * 「会话统计」：一块仪表盘。
 *
 * 不是时钟：外圈在正下方留一道缺口，中间一支指向右上方的指针，
 * 和参考图一致——统计的是速度、用时这类量，而不是当前时刻。
 */
export function GaugeIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M6.8 19.4A9 9 0 1 1 17.2 19.4" />
      <path d="m12 13 4.2-4.8" />
      <circle cx="12" cy="13" r="1.3" fill="currentColor" stroke="none" />
    </Svg>
  );
}

/** 「复制」：两张叠在一起的纸。消息脚注和代码块共用这套字形。 */
export function CopyIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="9" y="9" width="11" height="11" rx="2" />
      <path d="M5 15V6a2 2 0 0 1 2-2h9" />
    </Svg>
  );
}

/** 「回滚」：逆时针绕回去的箭头。只用于消息脚注的检查点入口。 */
export function RollbackIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M3 12a9 9 0 1 0 3-6.7L3 8" />
      <path d="M3 3v5h5" />
    </Svg>
  );
}

/**
 * 「用量」：一摞数据库圆盘。
 *
 * 和参考图一致：脚注里的服务商 / 模型 / token 全部收进这一颗图标，
 * 点开才看分项——不再把一长串数字摊在消息下面。
 */
export function UsageIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <ellipse cx="12" cy="5" rx="8" ry="3" />
      <path d="M4 5v14c0 1.7 3.6 3 8 3s8-1.3 8-3V5" />
      <path d="M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3" />
    </Svg>
  );
}


/** 「检查更新」：两个绕圈的箭头。 */
export function RefreshIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M20 11a8 8 0 0 0-14.3-4.7L3 9" />
      <path d="M3 4v5h5" />
      <path d="M4 13a8 8 0 0 0 14.3 4.7L21 15" />
      <path d="M21 20v-5h-5" />
    </Svg>
  );
}

/** 「退出」：电源键。 */
export function PowerIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3v9" />
      <path d="M6.3 6.3a8 8 0 1 0 11.4 0" />
    </Svg>
  );
}

export function SearchIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="11" cy="11" r="7" />
      <path d="m20 20-3.6-3.6" />
    </Svg>
  );
}

/**
 * 漏斗：技能左栏的筛选入口，挨着「收起侧边栏」。
 *
 * 外框和 `PanelLeftIcon` 对齐（x 3.5–20.5、y 4–20）：类名同样是 h-4，漏斗
 * 如果只占 4–20 / 5–19，放在一起会比收起图标小一圈（用户 2026-11-17 反馈）。
 */
export function FilterIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M3.5 4h17l-6.6 8.1V20l-3.8-2.1v-5.8L3.5 4Z" />
    </Svg>
  );
}

/** 「联网」：一个地球经纬网。和搜索的放大镜区分开，它表示整个联网的来源配置。 */
export function GlobeIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="12" r="9" />
      <path d="M3 12h18" />
      <path d="M12 3a14 14 0 0 1 0 18 14 14 0 0 1 0-18Z" />
    </Svg>
  );
}

/** 仅可查看：一只眼睛，只表示「能看」，不带任何动作的含义。 */
export function Eye(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12Z" />
      <circle cx="12" cy="12" r="3" />
    </Svg>
  );
}

/**
 * 「视图选项」：两条带滑块的横线。
 *
 * 它表示「换个看法」，不表示隐藏（那会让按钮在默认视图下看起来像在关什么）。
 * 当前是哪一种视图由下拉菜单里的勾选说明。
 */
export function ViewOptionsIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M4 8h6" />
      <circle cx="13" cy="8" r="2.5" />
      <path d="M15.5 8H20" />
      <path d="M4 16h1.5" />
      <circle cx="8.5" cy="16" r="2.5" />
      <path d="M11 16h9" />
    </Svg>
  );
}

export function EyeOff(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M3 3l18 18" />
      <path d="M10.6 5.7A9.6 9.6 0 0 1 12 5.5c6 0 9.5 6.5 9.5 6.5a17 17 0 0 1-3.4 4.2" />
      <path d="M6.4 6.7A17 17 0 0 0 2.5 12S6 18.5 12 18.5a9.7 9.7 0 0 0 3.8-.8" />
      <path d="M9.9 9.9a3 3 0 0 0 4.2 4.2" />
    </Svg>
  );
}

export function ArchiveIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3" y="4" width="18" height="5" rx="1" />
      <path d="M5 9v10a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V9" />
      <path d="M10 13h4" />
    </Svg>
  );
}

export function ArchiveRestoreIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3" y="4" width="18" height="5" rx="1" />
      <path d="M5 9v10a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V9" />
      <path d="M12 17v-5" />
      <path d="m9 15 3-3 3 3" />
    </Svg>
  );
}

/** 技能编辑器的「历史版本」。 */
export function HistoryIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M3.5 12a8.5 8.5 0 1 0 2.5-6" />
      <path d="M3 3.5V8h4.5" />
      <path d="M12 8v4.2l2.8 1.6" />
    </Svg>
  );
}

/** 「已置顶」：这条技能浮到「在用技能」列表最上面（只影响排序）。 */
export function PinIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M9 3h6l-1 5 3 3v2H7v-2l3-3-1-5Z" />
      <path d="M12 13v8" />
    </Svg>
  );
}

/** 「未置顶」：同一个图钉加一道斜杠，一眼能看出是关着的。 */
export function PinOffIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M9 3h6l-1 5 3 3v2H7v-2l3-3-1-5Z" />
      <path d="M12 13v8" />
      <path d="m4 4 16 16" />
    </Svg>
  );
}

/**
 * 「窗口置顶（开着）」：和 `PinIcon` 同一个图钉轮廓，填实。
 *
 * 用户 2026-12-21 定的：对话浮窗的图钉管的是**浮窗自己的窗口置顶**（不是会话
 * 置顶）。开着时用参考图 DHFC.png 里的实心图钉，没开时用 `PinIcon` 的空心
 * 图钉（参考 FCZD.png）。
 */
export function PinFilledIcon(props: IconProps) {
  return (
    <Svg {...props} fill="currentColor" stroke="currentColor" strokeWidth={1.2}>
      <path d="M9 3h6l-1 5 3 3v2H7v-2l3-3-1-5Z" />
      <path d="M12 13v8" fill="none" />
    </Svg>
  );
}

/**
 * 「在对话浮窗中打开」：大窗右上角开个口，嵌着一个小窗（画中画）。
 *
 * 形状照参考图 DHFC.png 重画（用户 2026-12-21 定）：外框和 `NewSessionIcon`
 * 同一种画法（18×18 圆角方框），小窗是同比例的正方形（7×7、圆角同比 0.78），
 * 上边和右边与大窗同线；大窗缺口沿对角线对称（上方、右侧直线段各长 5.5），
 * 端点与小窗留 1.7 空隙，同线但不连接（用户 2026-12-21 三轮定稿）。
 */
export function FloatWindowIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M10.5 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-5.5" />
      <rect x="14" y="3" width="7" height="7" rx="0.78" />
    </Svg>
  );
}

/**
 * 「在主窗口中打开」：外框右下角嵌着小窗，左上角一支指向左上的箭头。
 *
 * 就是参考图 DHFC.png 里浮窗顶栏的那颗（画中画收回主窗口），和
 * `FloatWindowIcon` 同一套尺寸与规则：小窗 7×7 落在右下角，下边和右边与
 * 外框同线、不连接（直线段各长 5.5）；箭头沿 45° 指向左上角，不碰外框和
 * 小窗（用户 2026-12-21 三轮定稿）。
 */
export function OpenInMainIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M10.5 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v5.5" />
      <rect x="14" y="14" width="7" height="7" rx="0.78" />
      <path d="M11.5 11.5 6.5 6.5" />
      <path d="M6.5 9.5V6.5h3" />
    </Svg>
  );
}

/**
 * 「已固定」：钉住不动——技能维护不会标过期或归档。
 *
 * 2026-11-23 从图钉换成锚：图钉让给「置顶」（只影响列表排序），两者不再
 * 长得一样。
 */
export function AnchorIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="5" r="2.5" />
      <path d="M12 7.5V21" />
      <path d="M5.5 12H3a9 9 0 0 0 18 0h-2.5" />
    </Svg>
  );
}

/** 「未固定」：同一个锚加一道斜杠。 */
export function AnchorOffIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="5" r="2.5" />
      <path d="M12 7.5V21" />
      <path d="M5.5 12H3a9 9 0 0 0 18 0h-2.5" />
      <path d="m4 4 16 16" />
    </Svg>
  );
}

/** 「已锁定」：模型不能改它。 */
export function LockIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="5" y="10" width="14" height="10" rx="2" />
      <path d="M8 10V7.5a4 4 0 0 1 8 0V10" />
    </Svg>
  );
}

/** 「未锁定」：锁扣是开着的。 */
export function LockOpenIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="5" y="11" width="14" height="9" rx="2" />
      <path d="M8 11V7.5a4 4 0 0 1 7.7-1.6" />
    </Svg>
  );
}

/** 「已托管」：外部技能交给 Kivai 维护（AI 接管，不是「维护」那项设置）。 */
export function SparkleIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3.5 13.7 9l5.5 1.7-5.5 1.7L12 18l-1.7-5.6L4.8 10.7 10.3 9 12 3.5Z" />
      <path d="M18.5 3v3M17 4.5h3" />
    </Svg>
  );
}

/** 「未托管」：同一个星芒加斜杠，和已托管分开。 */
export function SparkleOffIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3.5 13.7 9l5.5 1.7-5.5 1.7L12 18l-1.7-5.6L4.8 10.7 10.3 9 12 3.5Z" />
      <path d="m4 4 16 16" />
    </Svg>
  );
}

export function PlusIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 5v14M5 12h14" />
    </Svg>
  );
}

export function EllipsisIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="5" cy="12" r="1.4" fill="currentColor" stroke="none" />
      <circle cx="12" cy="12" r="1.4" fill="currentColor" stroke="none" />
      <circle cx="19" cy="12" r="1.4" fill="currentColor" stroke="none" />
    </Svg>
  );
}

/**
 * 粗点 `···`：会话标题栏和对话浮窗顶栏的「会话操作」专用。
 *
 * 参考图 DHFC.png 里的点明显更粗（用户 2026-12-21 定），和旁边的图标放一起
 * 才不显得小一号；侧栏会话列表仍用细点的 `EllipsisIcon`（那里明确不动）。
 */
export function EllipsisBoldIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="5" cy="12" r="2" fill="currentColor" stroke="none" />
      <circle cx="12" cy="12" r="2" fill="currentColor" stroke="none" />
      <circle cx="19" cy="12" r="2" fill="currentColor" stroke="none" />
    </Svg>
  );
}

export function PencilIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M4 20h4L19 9a2.8 2.8 0 0 0-4-4L4 16v4Z" />
      <path d="m13.5 6.5 4 4" />
    </Svg>
  );
}

/** 新建会话：方框 + 从右上斜插出来的笔（用户 2026-12-21 给的 XHH.png）。 */
export function NewSessionIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7" />
      <path d="M18.375 2.625a1 1 0 0 1 3 3l-9.013 9.014a2 2 0 0 1-.853.505l-2.873.84a.5.5 0 0 1-.62-.62l.84-2.873a2 2 0 0 1 .506-.852z" />
    </Svg>
  );
}

export function FolderIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V7Z" />
    </Svg>
  );
}

/**
 * 填充式图标：形状直接取自用户给的「新建项目.svg」（2048 视框）。
 *
 * 缩放到 24 视框后宽 20；原图线宽 128，再叠 64 描边，换算到 24 视框约 1.9，
 * 和其余描边图标（1.8）放在一起不会一边粗一边细。
 */
function SvgFilled({ className, children, ...rest }: SVGProps<SVGSVGElement>) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="currentColor"
      stroke="currentColor"
      strokeWidth={64}
      strokeLinejoin="round"
      strokeLinecap="round"
      className={className ?? "h-3.5 w-3.5"}
      aria-hidden="true"
      {...rest}
    >
      {children}
    </svg>
  );
}

const FOLDER_2048_CUT =
  "M608 256q45 0 77 9t58 24t46 31t40 31t44 23t55 10h992q27 0 50 10t40 27t28 41t10 50v896h-128V512H928q-31 0-54 9t-44 24t-41 31t-45 31t-58 23t-78 10H128v1024h1024v128H0V384q0-27 10-50t27-40t41-28t50-10zm0 256q24 0 42-4t33-13t29-20t32-27q-17-15-31-26t-30-20t-33-13t-42-5H128v128z";

// 同一轮廓，把被「＋」占掉的右下角补全。里面两段是反向子路径（空腔和标签
// 底下的缺口），靠 nonzero 填充挖空，方向别改。
const FOLDER_2048_FULL =
  "M608 256q45 0 77 9t58 24t46 31t40 31t44 23t55 10h992q27 0 50 10t40 27t28 41t10 50v1280H0V384q0-27 10-50t27-40t41-28t50-10zM1920 512H928q-31 0-54 9t-44 24t-41 31t-45 31t-58 23t-78 10H128v1024h1792zM608 512q24 0 42-4t33-13t29-20t32-27q-17-15-31-26t-30-20t-33-13t-42-5H128v128z";

// 选中的项目：同一轮廓整块实心（只留箭头镂空）。14px 下 1px 宽的青线和黑线
// 分不出颜色，实心之后一眼就能看出是强调色（用户 2026-11-04）。
const FOLDER_2048_SOLID =
  "M608 256q45 0 77 9t58 24t46 31t40 31t44 23t55 10h992q27 0 50 10t40 27t28 41t10 50v1280H0V384q0-27 10-50t27-40t41-28t50-10z";

const CHEVRON_2048 = "M1453 941l-429 430l-429-430l90-90l339 338l339-338z";

const PLUS_2048 = "M1792 1664h256v128h-256v256h-128v-256h-256v-128h256v-256h128z";

/** 「新建项目」：文件夹 + 中间的向下箭头 + 右下角加号。 */
export function NewProjectIcon(props: IconProps) {
  return (
    <SvgFilled {...props}>
      {/* 和 `ProjectIcon` 同一个变换：文件夹本体在视框里占的位置完全一致，
          加号只是从右下角多长出去一截，同一排图标不会错位（用户 2026-11-04）。 */}
      <g transform="translate(2 2) scale(0.009765625)">
        <path d={FOLDER_2048_CUT} />
        <path d={CHEVRON_2048} />
        <path d={PLUS_2048} />
      </g>
    </SvgFilled>
  );
}

/**
 * 项目（未选中）：文件夹 + 中间一个向下箭头，右下角补全（没有加号）。
 *
 * 和 `FolderIcon` 的区别靠中间那道箭头。选中态见 `ProjectSelectedIcon`。
 */
export function ProjectIcon(props: IconProps) {
  return (
    <SvgFilled {...props}>
      <g transform="translate(2 2) scale(0.009765625)">
        <path d={FOLDER_2048_FULL} />
        <path d={CHEVRON_2048} />
      </g>
    </SvgFilled>
  );
}

/**
 * 项目（选中）：同一个轮廓，填成实心的强调色，箭头镂空。
 *
 * 只靠颜色的话 14px 下和未选中几乎看不出差别（用户 2026-11-04 反馈），所以
 * 选中的这档把整个文件夹填实——形状还是这一个，只是从「线」变成「块」。
 */
export function ProjectSelectedIcon(props: IconProps) {
  return (
    <SvgFilled {...props} strokeWidth={0}>
      <g transform="translate(2 2) scale(0.009765625)">
        <path fillRule="evenodd" d={FOLDER_2048_SOLID + CHEVRON_2048} />
      </g>
    </SvgFilled>
  );
}

/**
 * 「新增模块」：两层叠起来的平面。
 *
 * 不能再用 `FolderPlusIcon`——那已经是「添加目录」，旁边还有个
 * `NewProjectIcon` 也长着文件夹的轮廓，同一个窗口里再加一个会被当成同一件事。
 * 叠层表达「把工具/插件收进一组」，和文件夹也拉得开。
 */
export function ModuleIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m12 3 9 4.5-9 4.5-9-4.5L12 3Z" />
      <path d="m3 12.5 9 4.5 9-4.5" />
      <path d="m3 17 9 4.5 9-4.5" />
    </Svg>
  );
}

/** 「打开」：从方框里伸出去的箭头——用默认程序打开，东西会离开这个列表。 */
export function ExternalLinkIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M14 4h6v6" />
      <path d="M20 4 11.5 12.5" />
      <path d="M19 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h4" />
    </Svg>
  );
}

/**
 * 「在资源管理器里显示」：一只掀开了盖的文件夹。
 *
 * 和上面的 `FolderIcon` 分开：那个是「这里是一个目录」，这个的动作是「去看它」，
 * 两个图标长得一样的话，用户点之前分不出哪个会打开新窗口。
 */
export function FolderOpenIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m6 14 1.5-2.9A2 2 0 0 1 9.2 10H20a2 2 0 0 1 1.9 2.5l-1.5 6a2 2 0 0 1-1.9 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.7.9l.8 1.2a2 2 0 0 0 1.7.9H18a2 2 0 0 1 2 2v2" />
    </Svg>
  );
}


/**
 * 「定位文件位置」：地图定位针（水滴形标记 + 中心点，类似百度地图的定位标记）。
 *
 * 工具行的媒体产出（音频 / 图片 / 视频）用它：动作侧重「找到这个文件在哪」，
 * 不用文件夹图标。
 */
export function LocateIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M20 10c0 6-8 12-8 12s-8-6-8-12a8 8 0 0 1 16 0Z" />
      <circle cx="12" cy="10" r="2.4" fill="currentColor" stroke="none" />
    </Svg>
  );
}

/**
 * 「添加目录」：文件夹里一个加号。
 *
 * 只表示「往列表里加一个目录」（添加工作目录、新建项目对话框里选目录）。
 * 新建项目本身用 `NewProjectIcon`，别混。
 */
export function FolderPlusIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M3 7a2 2 0 0 1 2-2h3.5l1.8 1.8H17a2 2 0 0 1 2 2V17a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V7Z" />
      <path d="M12 10.5v6M9 13.5h6" />
    </Svg>
  );
}

/**
 * 「产出」：一个打包好的盒子。
 *
 * 不能再用文件夹——侧边栏里的项目用的也是文件夹，两个入口长得一样的话，
 * 用户会把「产出」当成又一个项目区。盒子的轮廓（六边形 + 顶盖 + 中缝）
 * 和文件夹差得够远，14px 下也还认得出。
 */
export function PackageIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16Z" />
      <path d="m3.3 7 8.7 5 8.7-5" />
      <path d="M12 22V12" />
    </Svg>
  );
}

/**
 * 「扩展」：四格模块，右下角是加号。
 *
 * 原来用拼图——14px 下凸起和缺口会糊成一圈，和「产出」的六边形盒子也拉不开
 * 距离。四格表达「工具/插件按模块组织」，右下角的加号表达「还可以加」。
 */
export function ExtensionsIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3" y="3" width="7.5" height="7.5" rx="1.8" />
      <rect x="13.5" y="3" width="7.5" height="7.5" rx="1.8" />
      <rect x="3" y="13.5" width="7.5" height="7.5" rx="1.8" />
      <path d="M17.25 13.5v7.5M13.5 17.25h7.5" />
    </Svg>
  );
}

/**
 * 「管理组件」：一根标题栏横条 + 下面两块组件。
 *
 * 顶栏是连续的一条，和「扩展」的四宫格拉开；不加加号，避免被读成「新建」。
 */
export function TitlebarManageIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3" y="4" width="18" height="4.5" rx="1.5" />
      <rect x="3" y="12" width="8" height="8" rx="1.8" />
      <rect x="13" y="12" width="8" height="8" rx="1.8" />
    </Svg>
  );
}

/** 竖着的「···」：标题栏上不占宽度，点开是管理组件菜单。 */
export function MoreVerticalIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="5" r="1.4" fill="currentColor" stroke="none" />
      <circle cx="12" cy="12" r="1.4" fill="currentColor" stroke="none" />
      <circle cx="12" cy="19" r="1.4" fill="currentColor" stroke="none" />
    </Svg>
  );
}

/**
 * 「记忆」：一本摊开的笔记。
 *
 * 没有用大脑图标：16px 下两个半球的轮廓会糊成一团；笔记本的脊柱和两行字
 * 在这个尺寸下仍然能认出来。
 */
export function BookIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M5 4h11a2 2 0 0 1 2 2v14H7a2 2 0 0 1-2-2V4Z" />
      <path d="M9 4v16" />
      <path d="M12 9h3M12 13h3" />
    </Svg>
  );
}

/**
 * 「记忆」：左右两半的大脑轮廓（参考 JY.jpg 里的豆包记忆图标）。
 *
 * 和「操作文档」「MCP 提示词」用的 `BookIcon` 分开：记忆不是文档，语义别再混。
 * 用纯线框、不填底色，笔画粗细和大小跟工具栏的产出/扩展/设置保持一致
 * （24×24 视框、描边 1.8，由调用方的 `className` 决定实际尺寸）。
 */
export function MemoryIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M9.5 2A2.5 2.5 0 0 1 12 4.5v15a2.5 2.5 0 0 1-4.96.44 2.5 2.5 0 0 1-2.96-3.08 3 3 0 0 1-.34-5.58 2.5 2.5 0 0 1 1.32-4.24 2.5 2.5 0 0 1 1.98-3A2.5 2.5 0 0 1 9.5 2Z" />
      <path d="M14.5 2A2.5 2.5 0 0 0 12 4.5v15a2.5 2.5 0 0 0 4.96.44 2.5 2.5 0 0 0 2.96-3.08 3 3 0 0 0 .34-5.58 2.5 2.5 0 0 0-1.32-4.24 2.5 2.5 0 0 0-1.98-3A2.5 2.5 0 0 0 14.5 2Z" />
    </Svg>
  );
}

/** 「批量清理日常记忆」：左边两个勾选框，右边两条横线（待清理清单）。 */
export function MemoryBatchIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <rect x="3" y="4.5" width="5" height="5" rx="1" />
      <path d="m4.2 7 1 1 1.6-1.8" />
      <rect x="3" y="14.5" width="5" height="5" rx="1" />
      <path d="M11 7h10" />
      <path d="M11 17h10" />
    </Svg>
  );
}

export function ChevronRightIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m9 6 6 6-6 6" />
    </Svg>
  );
}

export function HelpIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="12" r="9" />
      <path d="M9.3 9a2.8 2.8 0 1 1 3.8 2.6c-.7.3-1.1.8-1.1 1.5v.4" />
      <path d="M12 17h.01" />
    </Svg>
  );
}

export function TrashIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M4 7h16" />
      <path d="M9 7V5h6v2" />
      <path d="m6 7 1 13h10l1-13" />
      <path d="M10 11v5M14 11v5" />
    </Svg>
  );
}

export function XIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m6 6 12 12M18 6 6 18" />
    </Svg>
  );
}

export function CheckIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="m5 12 5 5 9-10" />
    </Svg>
  );
}

/** 喇叭 + 声波：试听/播放当前音色。 */
export function SpeakerIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M4 9.5v5h3.5L12 18V6L7.5 9.5H4Z" />
      <path d="M15.5 9a4.2 4.2 0 0 1 0 6" />
      <path d="M18 6.5a8 8 0 0 1 0 11" />
    </Svg>
  );
}

/** 默认权限：盾牌里一个勾——能在工作目录里做事，但默认仍要确认。 */
export function ShieldCheckIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3 5 6v5c0 4.5 2.9 8.2 7 10 4.1-1.8 7-5.5 7-10V6l-7-3Z" />
      <path d="m9 12 2 2 4-4" />
    </Svg>
  );
}

/** 完全权限：盾牌里一个叹号。和确认框里的红色警告不是一个东西，这里只是选项图标。 */
export function ShieldAlertIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <path d="M12 3 5 6v5c0 4.5 2.9 8.2 7 10 4.1-1.8 7-5.5 7-10V6l-7-3Z" />
      <path d="M12 8v4" />
      <path d="M12 15.5v.01" />
    </Svg>
  );
}

/** 确认框顶上的红色警告：圆圈 + 叹号，比 `ShieldAlertIcon` 更像「停下看这里」。 */
export function CircleAlertIcon(props: IconProps) {
  return (
    <Svg {...props}>
      <circle cx="12" cy="12" r="9" />
      <path d="M12 7.5v5.5" />
      <path d="M12 16.5v.01" />
    </Svg>
  );
}
