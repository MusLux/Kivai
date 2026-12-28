import type { ToolRow } from "../types";

/**
 * 把一次工具调用翻译成人能一眼看懂的步骤标题。
 *
 * 界面上不再直接摆 `kivai_read_file` 这种内部名字（MCP 工具归「MCP 工具」、
 * 扩展动作归「扩展插件」，只有认不出的自定义工具原样显示名字）：
 * 思考 + 工具按 segments 排成一条时间线，连续同类调用合成一组，单步点开才看
 * 参数、完整输出、错误和 diff。
 */
export interface ToolStepInfo {
  /** 分组用：连续同一类的调用合并成一组。认不出的工具按名字单独一类。 */
  category: string;
  /** 完成后显示的一句话，如「读取了 src/app.ts」。 */
  label: string;
  /** 正在执行时显示的一句话，如「正在读取 src/app.ts…」。 */
  liveLabel: string;
  /** 不带「了」的短语，如「读取 src/app.ts」——等确认/准备中时拼状态用。 */
  plain: string;
  toolName: string;
}

type Obj = Record<string, unknown>;

const str = (v: unknown): string => {
  if (typeof v === "string") return v.trim();
  if (typeof v === "number" && Number.isFinite(v)) return String(v);
  return "";
};

const collapse = (s: string): string => s.replace(/\s+/g, " ").trim();

const short = (raw: string, max = 60): string => {
  const s = collapse(raw);
  return s.length > max ? `${s.slice(0, max)}…` : s;
};

function parseArgs(raw: string | null | undefined): Obj {
  if (typeof raw !== "string" || !raw.trim()) return {};
  try {
    const v: unknown = JSON.parse(raw);
    if (v && typeof v === "object" && !Array.isArray(v)) return v as Obj;
  } catch {
    /* 模型给的不是合法 JSON：按空参数处理，原文仍在单步详情里 */
  }
  return {};
}

function pathList(v: Obj): string[] {
  if (!Array.isArray(v.paths)) return [];
  return v.paths.map(str).filter(Boolean);
}

function pathOf(v: Obj): string {
  const paths = pathList(v);
  if (paths.length === 1) return paths[0];
  for (const key of ["path", "dir", "file", "url", "target"]) {
    const s = str(v[key]);
    if (s) return s;
  }
  return "";
}

function fallbackObject(v: Obj): string {
  for (const key of [
    "path",
    "dir",
    "name",
    "query",
    "pattern",
    "url",
    "title",
    "text",
    "prompt",
    "command",
    "id",
  ]) {
    const s = str(v[key]);
    if (s) return s;
  }
  const first = Object.values(v).find((x) => typeof x === "string" && x.trim());
  return typeof first === "string" ? first.trim() : "";
}

function build(
  category: string,
  toolName: string,
  verb: string,
  objectRaw: string,
  custom?: Partial<Pick<ToolStepInfo, "label" | "liveLabel" | "plain">>,
): ToolStepInfo {
  const object = short(objectRaw);
  const has = object.length > 0;
  return {
    category,
    toolName,
    label: custom?.label ?? (has ? `${verb}了 ${object}` : `${verb}了`),
    liveLabel: custom?.liveLabel ?? (has ? `正在${verb} ${object}…` : `正在${verb}…`),
    plain: custom?.plain ?? (has ? `${verb} ${object}` : verb),
  };
}

/** 翻译一次工具调用。MCP 工具和扩展动作归到对应中文类别；认不出的自定义工具原样显示名字。 */
export function describeTool(t: ToolRow): ToolStepInfo {
  const name = (t.name ?? "").trim() || "工具";
  const v = parseArgs(t.arguments);
  const rawArgs = typeof t.arguments === "string" ? t.arguments.trim() : "";

  switch (name) {
    case "kivai_read_file": {
      const paths = pathList(v);
      const object =
        paths.length > 1
          ? `${paths.length} 个文件`
          : paths[0] || str(v.path) || fallbackObject(v);
      return build("read", name, "读取", object || "文件");
    }
    case "kivai_read_image": {
      const paths = pathList(v);
      const object =
        paths.length > 1
          ? `${paths.length} 张图片`
          : paths[0]
            ? `图片 ${paths[0]}`
            : str(v.path)
              ? `图片 ${str(v.path)}`
              : "图片";
      return build("view_image", name, "查看", object);
    }
    case "kivai_list_dir": {
      const dir = str(v.path) || str(v.dir);
      return build("list_dir", name, "查看", dir ? `目录 ${dir}` : "目录");
    }
    case "kivai_repo_map":
      return build("list_dir", name, "查看", "仓库结构");
    case "kivai_search_files": {
      const query = str(v.query) || str(v.pattern) || str(v.name);
      const where = str(v.path);
      const object = [query, where].filter(Boolean).join(" · ");
      return build("search", name, "查找", object || "文件");
    }
    case "kivai_grep": {
      const pattern = str(v.pattern);
      const where = str(v.path);
      const glob = str(v.glob);
      const object = [
        pattern ? `“${short(pattern, 40)}”` : "",
        where && where !== "." ? where : "",
        glob,
      ]
        .filter(Boolean)
        .join(" · ");
      return build("search", name, "搜索", object || "内容");
    }
    case "kivai_ocr_image": {
      const image = pathOf(v);
      return build("ocr", name, "识别", image ? `图片 ${image}` : "图片文字");
    }
    case "kivai_transcribe_audio": {
      const audio = pathOf(v);
      return build("transcribe", name, "转写", audio ? `音频 ${audio}` : "音频");
    }
    case "kivai_write_file":
      return build("write", name, "写入", str(v.path) || "文件");
    case "kivai_edit_file":
      return build("edit", name, "修改", str(v.path) || "文件");
    case "kivai_apply_patch": {
      const patch = typeof v.patch === "string" ? v.patch : "";
      const files: string[] = [];
      for (const m of patch.matchAll(/^\*\*\* (?:Add|Update|Delete) File: (.+)$/gm)) {
        files.push(m[1].trim());
      }
      const object =
        files.length > 1
          ? `${files.length} 个文件`
          : files[0] || str(v.path) || "文件";
      return build("edit", name, "修改", object);
    }
    case "kivai_open": {
      const target = str(v.path) || str(v.url) || str(v.target);
      return build("open", name, "打开", target || "文件");
    }
    case "kivai_launch_app": {
      const app = str(v.name) || str(v.program) || str(v.app);
      return build("open", name, "启动", app || "应用");
    }
    case "kivai_run_command": {
      const prog = str(v.program) || str(v.command);
      const argv = Array.isArray(v.args)
        ? v.args.map(str).filter(Boolean).join(" ")
        : "";
      const bg = v.background === true ? "（后台）" : "";
      const object = `${prog}${argv ? ` ${argv}` : ""}${bg}`.trim();
      return build("shell", name, "运行", object || "命令");
    }
    case "kivai_shell":
    case "kivai_terminal": {
      const cmd = str(v.command) || str(v.cmd) || str(v.script);
      return build("shell", name, "运行", cmd ? short(cmd, 50) : "终端命令");
    }
    case "kivai_command_task": {
      const id = str(v.id);
      if (str(v.action) === "stop") {
        return build("background", name, "停止", id ? `后台命令 ${id}` : "后台命令");
      }
      if (!id) return build("background", name, "查看", "后台任务列表");
      const ms = typeof v.wait_ms === "number" ? v.wait_ms : 0;
      return build(
        "background",
        name,
        "查看",
        `后台命令 ${id}${ms > 0 ? `（等 ${Math.round(ms / 1000)}s）` : ""}`,
      );
    }
    // 以下旧工具名留给历史记录回放（已删除/合并）。
    case "kivai_command_output": {
      const id = str(v.id);
      if (!id) return build("background", name, "查看", "后台任务列表");
      const ms = typeof v.wait_ms === "number" ? v.wait_ms : 0;
      return build(
        "background",
        name,
        "查看",
        `后台命令 ${id}${ms > 0 ? `（等 ${Math.round(ms / 1000)}s）` : ""}`,
      );
    }
    case "kivai_command_stop": {
      const id = str(v.id);
      return build("background", name, "停止", id ? `后台命令 ${id}` : "后台命令");
    }
    case "kivai_ui_windows":
      return build("ui", name, "查看", "窗口列表");
    case "kivai_ui_controls": {
      const win = str(v.window);
      return build("ui", name, "查看", win ? `${win} 的控件` : "窗口控件");
    }
    case "kivai_ui_wait": {
      const win = str(v.window);
      return build("ui", name, "等待", "", {
        label: win ? `等待窗口 ${win} 就绪` : "等待窗口就绪",
        liveLabel: win ? `正在等待窗口 ${win}…` : "正在等待窗口…",
        plain: win ? `等待窗口 ${win}` : "等待窗口",
      });
    }
    case "kivai_ui_act": {
      const win = str(v.window);
      const action = str(v.action);
      const ctrl = v.control as Obj | undefined;
      const ctrlName =
        ctrl && typeof ctrl === "object" && typeof ctrl.name === "string"
          ? ctrl.name.trim()
          : "";
      const object = [win, action, ctrlName].filter(Boolean).join(" · ");
      return build("ui", name, "操作", object || "窗口");
    }
    case "kivai_screenshot": {
      const win = str(v.window);
      return build("screenshot", name, "截取", win ? `窗口 ${win}` : "屏幕");
    }
    case "kivai_output": {
      const title = str(v.title) || str(v.path) || str(v.name);
      return build("output", name, "登记", title || "产出");
    }
    case "kivai_read_page": {
      const url = str(v.url);
      return build("web", name, "读取", url || "浏览器页面");
    }
    case "kivai_browser": {
      const action = str(v.action);
      const target = str(v.url) || str(v.selector);
      const object = [action, target].filter(Boolean).join(" · ");
      return build("web", name, "操作", object || fallbackObject(v) || "浏览器");
    }
    case "kivai_web_search": {
      const query = str(v.query) || str(v.q);
      return build("web", name, "搜索", query ? `“${short(query, 40)}”` : "网页");
    }
    case "kivai_web_fetch": {
      const url = str(v.url);
      return build("web", name, "抓取", url || "网页");
    }
    case "kivai_generate_image":
    case "kivai_generate_video": {
      const kind = name === "kivai_generate_video" ? "视频" : "图片";
      const prompt = str(v.prompt) || str(v.description);
      return build("media", name, "生成", prompt ? `${kind}“${short(prompt, 24)}”` : kind);
    }
    case "kivai_generate_speech": {
      const text = str(v.text) || str(v.content);
      const voice = str(v.voice);
      const object = text
        ? `配音“${short(text, 24)}”`
        : voice
          ? `配音（${voice}）`
          : "配音";
      return build("media", name, "生成", object);
    }
    case "kivai_skill": {
      const action = str(v.action);
      const skillName = str(v.name) || str(v.path);
      const query = str(v.query);
      if (action === "list") return build("skill", name, "查看", "技能列表");
      if (action === "search") {
        return build("skill", name, "搜索", query ? `技能“${short(query, 30)}”` : "技能");
      }
      if (action === "read") {
        return build("skill", name, "查看", skillName ? `技能 ${skillName}` : "技能");
      }
      return build("skill", name, "使用", skillName ? `技能 ${skillName}` : "技能");
    }
    case "kivai_skill_draft": {
      const skillName = str(v.name);
      return build("skill", name, "起草", skillName ? `技能 ${skillName}` : "技能");
    }
    case "kivai_extension_doc": {
      const topic = str(v.topic) || str(v.name) || str(v.path);
      return build("skill", name, "阅读", topic ? `扩展文档 ${topic}` : "扩展文档");
    }
    case "kivai_memory_search": {
      const query = str(v.query) || str(v.q);
      return build("memory", name, "检索", query ? `记忆“${short(query, 30)}”` : "记忆");
    }
    case "kivai_plan":
      return build("plan", name, "更新", "执行计划");
    case "kivai_relay_dispatch": {
      const title = str(v.title);
      return build(
        "relay",
        name,
        "派发",
        title ? `外部任务「${short(title, 30)}」` : "外部任务",
      );
    }
    case "kivai_relay_status": {
      const id = str(v.task_id);
      return build("relay", name, "查看", id ? `外部任务 ${id}` : "外部任务列表");
    }
    case "kivai_relay_respond": {
      const id = str(v.task_id);
      const action = str(v.action) === "cancel" ? "取消" : "回复";
      return build("relay", name, "处理", id ? `外部任务 ${id}（${action}）` : "外部任务");
    }
    case "kivai_tool_result": {
      const id = str(v.id) || str(v.archive_id);
      return build("tool_result", name, "取回", id ? `工具结果 ${id}` : "工具结果");
    }
    case "kivai_load": {
      const groups = Array.isArray(v.groups) ? v.groups.map(str).filter(Boolean) : [];
      const list = groups.join("、");
      return build("load", name, "加载", list, {
        label: list ? `加载了工具组 ${list}` : "加载了工具组",
        liveLabel: list ? `正在加载工具组 ${list}…` : "正在加载工具组…",
        plain: list ? `加载工具组 ${list}` : "加载工具组",
      });
    }
    case "list_subagents":
      // 和 `spawn_subagent` 分开归类：查看名单不是派活，混在一起汇总行会说成
      // 「派出了子 Agent」，连续调用还会被合并成一组。
      return build("subagent_list", name, "查看", "子 Agent 列表");
    case "spawn_subagent": {
      const target = str(v.name);
      return build("subagent", name, "派出", target ? `子 Agent ${target}` : "子 Agent");
    }
    default: {
      const detail = short(fallbackObject(v) || rawArgs, 40);
      if (name.startsWith("mcp__")) {
        const full = detail ? `${name} · ${detail}` : name;
        return build("mcp", name, "调用", full, {
          label: `调用了 MCP 工具 ${full}`,
          liveLabel: `正在调用 MCP 工具 ${name}…`,
          plain: `调用 MCP 工具 ${full}`,
        });
      }
      if (name.startsWith("ext__")) {
        const full = detail ? `${name} · ${detail}` : name;
        return build("ext", name, "调用", full, {
          label: `调用了扩展插件 ${full}`,
          liveLabel: `正在调用扩展插件 ${name}…`,
          plain: `调用扩展插件 ${full}`,
        });
      }
      const object = short(fallbackObject(v) || rawArgs, 50);
      return {
        category: `other:${name}`,
        toolName: name,
        label: object ? `${name} · ${object}` : name,
        liveLabel: `正在运行 ${name}…`,
        plain: object ? `${name} ${object}` : name,
      };
    }
  }
}

const GROUP_LABEL: Record<string, (n: number) => string> = {
  read: (n) => `读取了 ${n} 个文件`,
  view_image: (n) => `查看了 ${n} 张图片`,
  list_dir: (n) => `查看了 ${n} 次目录`,
  search: (n) => `搜索了 ${n} 次`,
  ocr: (n) => `识别了 ${n} 张图片`,
  transcribe: (n) => `转写了 ${n} 段音频`,
  write: (n) => `写入了 ${n} 个文件`,
  edit: (n) => `修改了 ${n} 个文件`,
  open: (n) => `打开了 ${n} 项`,
  shell: (n) => `运行了 ${n} 条命令`,
  background: (n) => `处理了 ${n} 次后台命令`,
  ui: (n) => `操作界面 ${n} 次`,
  screenshot: (n) => `截取了 ${n} 张屏幕`,
  web: (n) => `联网查询了 ${n} 次`,
  media: (n) => `生成了 ${n} 个媒体文件`,
  skill: (n) => `查看了 ${n} 次技能`,
  memory: (n) => `检索了 ${n} 次记忆`,
  plan: (n) => `更新了 ${n} 次计划`,
  output: (n) => `登记了 ${n} 个产出`,
  relay: (n) => `处理了 ${n} 次外部任务`,
  tool_result: (n) => `取回了 ${n} 份工具结果`,
  load: (n) => `加载了 ${n} 个工具组`,
  subagent: (n) => `派出了 ${n} 个子 Agent`,
  subagent_list: (n) => `查看了 ${n} 次子 Agent 列表`,
  mcp: (n) => `调用了 ${n} 次 MCP 工具`,
  ext: (n) => `调用了 ${n} 次扩展插件`,
};

/** 合并组的标题；同类连续调用显示成一句总括，而不是重复 N 遍单步标题。 */
export function groupLabel(category: string, count: number, toolName: string): string {
  const make = GROUP_LABEL[category];
  return make ? make(count) : `${toolName} × ${count}`;
}

/** 单步展开时把参数格式化成缩进 JSON；不是 JSON 就原样显示。 */
export function prettyArgs(raw: string | null | undefined): string {
  const text = typeof raw === "string" ? raw : "";
  if (!text.trim()) return "（没有参数）";
  try {
    return JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    return text;
  }
}

/** 详情面板里最多显示多少字符（参数/输出可能很大，避免一次塞进太多 DOM）。 */
export const DETAIL_DISPLAY_MAX_CHARS = 20_000;

export function clipForDetail(text: string): { text: string; clipped: boolean } {
  if (text.length <= DETAIL_DISPLAY_MAX_CHARS) return { text, clipped: false };
  return {
    text: text.slice(0, DETAIL_DISPLAY_MAX_CHARS),
    clipped: true,
  };
}


/** 过程汇总行里每一类工具的短语，顺序按第一次出现。 */
const SUMMARY_ACTIONS: Record<string, string> = {
  read: "读取了文件",
  view_image: "读取了图片",
  list_dir: "查看了目录",
  search: "搜索了内容",
  ocr: "识别了图片",
  transcribe: "转写了音频",
  write: "写入了文件",
  edit: "修改了文件",
  open: "打开了内容",
  shell: "执行了命令",
  background: "处理后端命令",
  ui: "操作了界面",
  screenshot: "截取了屏幕",
  web: "联网查询",
  media: "生成了媒体",
  skill: "查看了技能",
  memory: "检索了记忆",
  plan: "更新了计划",
  output: "登记了产出",
  relay: "处理了外部任务",
  tool_result: "取回了工具结果",
  load: "加载了工具组",
  subagent: "派出了子 Agent",
  subagent_list: "查看了子 Agent 列表",
  mcp: "调用了 MCP 工具",
  ext: "调用了扩展插件",
};

/**
 * 展开区顶部那句过程汇总，例如「执行了命令，读取了图片，写入了文件等」。
 * 没有工具调用就返回空串（界面不显示这一行）。
 */
export function processSummary(tools: ToolRow[]): string {
  if (tools.length === 0) return "";
  const seen = new Set<string>();
  const actions: string[] = [];
  for (const t of tools) {
    const info = describeTool(t);
    if (seen.has(info.category)) continue;
    seen.add(info.category);
    actions.push(SUMMARY_ACTIONS[info.category] ?? info.toolName);
  }
  const shown = actions.slice(0, 3);
  const more = actions.length > shown.length;
  return `${shown.join("，")}${more ? "等" : ""}`;
}

/** 思考行头部展示的内容开头：压成一行，超长截断。不再显示字数。 */
export function thinkingExcerpt(text: string, max = 84): string {
  const s = collapse(text);
  return s.length > max ? `${s.slice(0, max)}…` : s;
}


/** 单步行按参考图写成「动作 · 对象」，例如「运行命令 · npm test」。 */
const ROW_VERBS: Record<string, string> = {
  read: "读取文件",
  view_image: "读取图片",
  list_dir: "查看目录",
  ocr: "识别图片",
  transcribe: "转写音频",
  write: "写入文件",
  edit: "修改文件",
  open: "打开",
  shell: "运行命令",
  background: "后台命令",
  ui: "界面操作",
  screenshot: "截图",
  media: "生成",
  skill: "技能",
  memory: "记忆",
  output: "产出",
  relay: "外部任务",
  tool_result: "取回结果",
  load: "加载工具组",
  subagent: "子 Agent",
  subagent_list: "子 Agent",
  mcp: "MCP 工具",
  ext: "扩展插件",
};

/** 标签对象里和动作名词重复的前缀（如「查看图片 path」改成「读取图片 · path」）。 */
const ROW_OBJECT_PREFIX: Record<string, string> = {
  view_image: "图片",
  list_dir: "目录",
  ocr: "图片",
  transcribe: "音频",
  background: "后台命令",
  skill: "技能",
  memory: "记忆",
  output: "产出",
  relay: "外部任务",
  tool_result: "工具结果",
  load: "工具组",
  subagent: "子 Agent",
  subagent_list: "子 Agent",
  mcp: "MCP 工具",
  ext: "扩展插件",
};

export function rowTitle(t: ToolRow): string {
  const info = describeTool(t);
  if (info.category.startsWith("other:")) return info.label;
  const m = /^(.+?)了(?:\s+(.+))?$/.exec(info.label);
  if (!m) return info.label;
  const verb = ROW_VERBS[info.category] ?? m[1];
  let object = m[2] ?? "";
  const prefix = ROW_OBJECT_PREFIX[info.category];
  if (prefix && object.startsWith(prefix)) {
    object = object.slice(prefix.length).replace(/^[\s·]+/, "");
  }
  return object ? `${verb} · ${object}` : verb;
}
