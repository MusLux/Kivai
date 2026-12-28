import type { SkillDraftListItem, SkillListItem } from "../types";

/**
 * 技能左栏的筛选条件（2026-11-17 第二次定稿）。
 *
 * 菜单是一棵扁平的纵向列表：
 * - 全部选中：一次把项目、全局、归档技能、自动化三项全选上；已经全选时
 *   再点一下全不选；
 * - 项目技能：展开二级列表，每个在建项目一个可勾选项；
 * - 全局技能：一项；
 * - 归档技能：一项，控制左栏「归档技能」分区（默认不勾）；
 * - 自动化：展开二级列表，自动沉淀 / 技能维护 / 提示词索引三项；
 * - 重置筛选条件：回到默认值。
 *
 * 项目/全局的选择**同时**管「在用技能」「归档技能」「待审核」三块；自动化
 * 只筛自动化那一块。
 * 项目 + 全局一个都没选时，技能和待审核两块一起隐藏（连标题和搜索）。
 * 默认只选全局技能 + 自动沉淀 / 技能维护，提示词索引和所有项目都不选。
 */
export const GLOBAL_FILTER_KEY = "global";

export type AutomationView = "review" | "curator" | "index";

export const AUTOMATION_VIEWS: AutomationView[] = ["review", "curator", "index"];

/** 默认勾选的自动化项。提示词索引默认不勾（用户 2026-11-17 定的）。 */
export const DEFAULT_AUTOMATION_VIEWS: AutomationView[] = [
  "review",
  "curator",
];

export type SkillFilter = {
  /** 已选中的项目 id；空的表示项目技能一个都不显示。 */
  projects: string[];
  /** 全局技能和全局草稿是否显示。 */
  global: boolean;
  automation: AutomationView[];
  /**
   * 左栏「归档技能」分区显不显示。默认不勾（归档条目平时不占地方）；
   * 项目/全局的勾选仍然同时筛它。
   */
  archived: boolean;
};

/** 每次给一份新对象/新数组，免得调用方拿到的默认值被无意改掉。 */
export function defaultSkillFilter(): SkillFilter {
  return {
    projects: [],
    global: true,
    automation: [...DEFAULT_AUTOMATION_VIEWS],
    archived: false,
  };
}

const FILTER_KEY = "kivai.skillsFilter.v2";
/** 旧数据没有版本号；从这一版起写进去，默认值再改时只迁移没动过的旧默认。 */
const FILTER_VERSION = 4;

type StoredSkillFilter = Partial<SkillFilter> & { version?: number };

function stringList(value: unknown): string[] | null {
  if (!Array.isArray(value)) return null;
  if (!value.every((item) => typeof item === "string")) return null;
  return [...new Set(value)];
}

function automationList(value: unknown): AutomationView[] | null {
  const list = stringList(value);
  if (!list) return null;
  return list.filter((item): item is AutomationView =>
    (AUTOMATION_VIEWS as string[]).includes(item),
  );
}

export function readSkillFilter(): SkillFilter {
  try {
    const raw = localStorage.getItem(FILTER_KEY);
    if (!raw) return defaultSkillFilter();
    const value = JSON.parse(raw) as StoredSkillFilter;
    const projects = stringList(value.projects) ?? [];
    const global =
      typeof value.global === "boolean" ? value.global : true;
    // 旧版没有这一项：按「默认不显示」处理，用户动过的选择原样保留。
    const archived = value.archived === true;
    let automation =
      automationList(value.automation) ?? [...DEFAULT_AUTOMATION_VIEWS];
    // 旧版没有 version，默认是自动化三项全选。存下来的如果正好是那个旧默认，
    // 按新默认去掉提示词索引；用户动过的选择（选了项目、关了别的项）原样保留。
    if (
      value.version === undefined &&
      projects.length === 0 &&
      global &&
      automation.length === AUTOMATION_VIEWS.length &&
      AUTOMATION_VIEWS.every((view) => automation.includes(view))
    ) {
      automation = [...DEFAULT_AUTOMATION_VIEWS];
    }
    return { projects, global, automation, archived };
  } catch {
    return defaultSkillFilter();
  }
}

export function writeSkillFilter(filter: SkillFilter) {
  try {
    localStorage.setItem(
      FILTER_KEY,
      JSON.stringify({ ...filter, version: FILTER_VERSION }),
    );
  } catch {
    // 存不下只影响下次启动，当前这一屏照常筛
  }
}

/** 某条项目/全局条目是否被选中。`projectId = null` 就是全局。 */
export function isScopeSelected(
  projectId: string | null,
  filter: SkillFilter,
): boolean {
  return projectId === null
    ? filter.global
    : filter.projects.includes(projectId);
}

export function filterSkills(
  skills: SkillListItem[],
  filter: SkillFilter,
): SkillListItem[] {
  return skills.filter((skill) =>
    isScopeSelected(skill.projectId, filter),
  );
}

export function filterDrafts(
  drafts: SkillDraftListItem[],
  filter: SkillFilter,
): SkillDraftListItem[] {
  return drafts.filter((draft) =>
    isScopeSelected(draft.projectId, filter),
  );
}
