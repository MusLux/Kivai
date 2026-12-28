import type { SkillOrigin, SkillScope } from "../types";

/**
 * 技能的作用域副标题。
 *
 * 项目技能显示「项目 · 项目名」，和全局那条「全局」对齐；`.agents` / `.kivai`
 * 这种来源只在归属标签和路径里出现。管理侧栏跨项目列出技能，正常每条项目技能
 * 都带着自己的项目名；万一缺了也只退回「项目」，不再提「工作目录」。
 */
export function skillScopeLabel(scope: SkillScope, projectName: string | null): string {
  if (scope === "global") return "全局";
  return projectName ? `项目 · ${projectName}` : "项目";
}

/**
 * 技能的归属：项目自带的 `.agents` 资产，还是 Kivai 沉淀/维护的。
 *
 * 作用域副标题仍然只写「项目 · 项目名」/「全局」；归属单独放在说明行里，
 * 不把 `.agents` / `.kivai` 这种目录名漏到界面上。「外部技能」是用户 2026-11-17
 * 定的说法（原来叫「项目自带」）：这类技能在项目目录里，但不归 Kivai 管。
 */
export function skillOwnershipLabel(origin: SkillOrigin): string {
  switch (origin) {
    case "agents":
      return "外部技能";
    case "kivai":
      return "Kivai 沉淀";
    case "global":
      return "全局";
  }
}
