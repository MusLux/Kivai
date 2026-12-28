/**
 * 左栏「在用技能」的置顶（2026-11-23）。
 *
 * 置顶只影响列表排序：浮到最上面，和置顶会话一样整体上浮、不做单独分区。
 * 它和技能状态里的「固定」（`pinned`，技能维护不标过期、不归档）是两件事，
 * 故意分开存：
 *
 * - 这里存在 `localStorage`，按「项目 + 来源 + 目录名」记；
 * - 未托管的 `.agents` 技能没有 `.state` 文件，也能置顶；
 * - 归档会清 `.state`，但不会影响这里的排序偏好（归档分区不参与置顶）。
 *
 * 技能改名或挪走后旧 key 会留在里面，读列表时用不上；不做清理也没关系。
 */

const KEY = "kivai.skillPins.v1";

export function readSkillPins(): Set<string> {
  try {
    const raw = localStorage.getItem(KEY);
    if (!raw) return new Set();
    const value: unknown = JSON.parse(raw);
    if (!Array.isArray(value)) return new Set();
    return new Set(
      value.filter((item): item is string => typeof item === "string"),
    );
  } catch {
    return new Set();
  }
}

export function writeSkillPins(pins: Set<string>) {
  try {
    localStorage.setItem(KEY, JSON.stringify([...pins]));
  } catch {
    // 存不下就算了，不影响当前这一屏的排序
  }
}
