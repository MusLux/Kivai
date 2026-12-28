/**
 * 左栏的「偏好」：每个分区展没展开。
 *
 * 这些和主题、栏宽一样，是「这辆车怎么摆」的偏好，不属于某一条会话；存在
 * `localStorage` 里，下次启动照原样摆回来。**不存**搜索内容，也不存当前选中的
 * 技能/草稿/自动化面板——那些是这一屏的临时状态。
 *
 * 左栏本身开没开、停在项目/会话还是子 Agent/技能，**不存**（用户 2026-11-18
 * 定）：每次启动固定展开、固定停在项目/会话，不收上次手动收起的选择，也不
 * 恢复上次的面孔；只有窗口太窄时由 App 那一侧自动收起。
 */

export const PREF_KEYS = {
  projectsOpen: "kivai.projectsOpen",
  agentsSectionOpen: "kivai.agentsSectionOpen",
  skillsSectionOpen: "kivai.skillsSection.skills",
  archivedSectionOpen: "kivai.skillsSection.archived",
  draftsSectionOpen: "kivai.skillsSection.drafts",
  automationSectionOpen: "kivai.skillsSection.automation",
} as const;

export function readFlag(key: string, fallback: boolean): boolean {
  try {
    const raw = localStorage.getItem(key);
    if (raw === null) return fallback;
    return raw === "1";
  } catch {
    return fallback;
  }
}

export function writeFlag(key: string, value: boolean) {
  try {
    localStorage.setItem(key, value ? "1" : "0");
  } catch {
    // 存不下就算了，不影响当前这一屏
  }
}
