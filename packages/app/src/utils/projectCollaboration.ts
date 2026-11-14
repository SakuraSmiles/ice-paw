import { shortCode } from "./refs";

/** 项目内的固定功能名称，与存储的会话标题分离。 */
export const PROJECT_COLLABORATION_LABEL = "项目协作";

/** 跨项目、折叠入口和归档记录需保留所属上下文；仅生成展示名，不改写历史标题。 */
export function projectCollaborationTitle(
  conversation: { id: string; title?: string | null },
  projectName?: string | null,
): string {
  const context = projectName?.trim() || conversation.title?.trim();
  if (!context) return `${PROJECT_COLLABORATION_LABEL} #${shortCode(conversation.id)}`;
  return `${context} · ${PROJECT_COLLABORATION_LABEL}`;
}
