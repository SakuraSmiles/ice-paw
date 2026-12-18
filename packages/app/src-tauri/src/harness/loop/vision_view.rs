//! 回合内无视觉档位的请求视图（2026-12-18）。
//!
//! 降级链把回合换到无视觉能力的模型档位后，发往该档位的请求里不能再出现 `Image`
//! 块——会被拒绝，且这类错误不属于触发换档的类别，回合直接报错。常规路径上缓冲区
//! 本就是干净视图（回合起点 `ModalCapabilityStage`、阶段 G 的剥离）；这里兜的是
//! **换档**：视觉档位期间留下的原图还在缓冲区里。
//!
//! 处理规则与回合起点同源（`context::stages::ModalCapabilityStage`）：
//! - 本回合用户消息 → 用换档时算好的代读视图（`LoopContext::non_vision_user_blocks`）；
//! - 其余消息（历史、工具结果）→ 剥成诚实标记，不重复代读——可重新获取的图让模型
//!   自己再调工具，门② 会按无视觉路径给代读文本。
//!
//! 只改发出的那份副本：缓冲区里的原图不动，回探切回视觉档位时原样恢复。

use crate::harness::attachments::is_modality_hint;
use crate::harness::modal::strip_image_blocks_to_marker;
use crate::infra::protocol::{ChatMessage, ContentBlock};

use super::context::LoopContext;

/// [`non_vision_view`] 的纯函数内核（不依赖 [`LoopContext`]，便于单测）。
///
/// 返回改写的消息条数。`user_view` 缺失、或本身含图（不该发生）时弃用视图、回落到
/// 对原内容剥标记——宁可让模型少看到图，也不向无视觉能力的模型发原图；原内容里的
/// 正文保留。发送侧注入的视觉元提示（「你已直接收到 N 张图」）一并滤掉：它与
/// 「图片已省略」自相矛盾。
pub(crate) fn non_vision_view_of(
    messages: &mut [ChatMessage],
    turn_user_idx: Option<usize>,
    user_view: Option<&[ContentBlock]>,
) -> usize {
    let mut rewritten = 0usize;
    for (idx, msg) in messages.iter_mut().enumerate() {
        if !msg.content.iter().any(ContentBlock::is_image) {
            continue;
        }
        let cached_view = if turn_user_idx == Some(idx) {
            user_view
        } else {
            None
        };
        // 缓存视图由 `adapt_blocks_for_vision` 产出，正常不含图；万一含图就整个弃用、
        // 回落到对原内容剥标记——「无视觉档位不收 Image」不依赖上游自觉，且用户的
        // 正文不能跟着视图一起丢。
        msg.content = match cached_view.filter(|v| !v.iter().any(ContentBlock::is_image)) {
            Some(view) => view.to_vec(),
            None => strip_image_blocks_to_marker(&without_modality_hint(&msg.content)),
        };
        rewritten += 1;
    }
    rewritten
}

/// 去掉发送侧注入的视觉元提示，其余块原样克隆。
fn without_modality_hint(blocks: &[ContentBlock]) -> Vec<ContentBlock> {
    blocks
        .iter()
        .filter(|b| !is_modality_hint(b))
        .cloned()
        .collect()
}

/// 请求出口闸：当前档位无视觉能力时，把这次请求的消息列表改写为无视觉视图。
/// 调用方只在 `!ctx.eff_vision` 时调用（视觉档位零开销直通）。
pub(crate) fn non_vision_view(ctx: &LoopContext, messages: &mut [ChatMessage]) -> usize {
    non_vision_view_of(
        messages,
        ctx.turn_user_idx,
        ctx.non_vision_user_blocks.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::attachments::build_modality_hint;

    fn img(tag: &str) -> ContentBlock {
        ContentBlock::image(tag, "image/png")
    }

    fn user_msg(blocks: Vec<ContentBlock>) -> ChatMessage {
        ChatMessage {
            role: "user".into(),
            content: blocks,
            source_rowid: None,
            source_seq: None,
        }
    }

    fn images_of(msg: &ChatMessage) -> usize {
        msg.content.iter().filter(|b| b.is_image()).count()
    }

    fn text_of(msg: &ChatMessage) -> String {
        ContentBlock::join_text(&msg.content)
    }

    /// 无图消息原样通过（绝大多数消息走这条——非视觉档位的每个请求都要过这道闸，
    /// 不能有改写开销）。
    #[test]
    fn image_free_messages_are_untouched() {
        let mut msgs = vec![
            ChatMessage::from_text("system", "s"),
            user_msg(vec![ContentBlock::text("hi")]),
        ];
        assert_eq!(non_vision_view_of(&mut msgs, Some(1), None), 0);
        assert_eq!(msgs[1].content.len(), 1);
    }

    /// 本回合用户消息换上缓存视图；历史 / 工具结果消息剥成标记、正文保留；
    /// 与图片无关的消息不动。
    #[test]
    fn current_user_message_takes_cached_view_and_others_get_markers() {
        let hint = build_modality_hint(&[img("cur")]).expect("有图应返回提示块");
        let view = vec![ContentBlock::text(
            "[系统提示：本次消息含 1 张图片，当前模型不支持视觉，已尝试代读。]",
        )];
        let mut msgs = vec![
            // 历史工具结果载体（role=user）：正文 + 旧图
            user_msg(vec![
                ContentBlock::ToolResult {
                    tool_use_id: "t1".into(),
                    content: r#"{"path":"old.png"}"#.into(),
                    is_error: Some(false),
                },
                img("old"),
            ]),
            ChatMessage::from_text("assistant", "ok"),
            // 本回合用户消息：元提示 + 原图 + 正文
            user_msg(vec![hint, img("cur"), ContentBlock::text("这张图是什么颜色")]),
            ChatMessage::from_text("system", "钩子临时注入"),
        ];

        let n = non_vision_view_of(&mut msgs, Some(2), Some(&view));

        assert_eq!(n, 2, "只改写含图的两条");
        // 本回合用户消息 = 缓存视图（原图与元提示都不外发）
        assert_eq!(images_of(&msgs[2]), 0);
        assert_eq!(text_of(&msgs[2]), view[0].as_text().unwrap());
        // 历史工具结果：ToolResult 正文原样 + 一条诚实标记
        assert!(matches!(msgs[0].content[0], ContentBlock::ToolResult { .. }));
        assert_eq!(images_of(&msgs[0]), 0);
        let history = text_of(&msgs[0]);
        assert!(history.contains("曾含 1 张图片"), "{history}");
        // 其余消息不动
        assert_eq!(msgs[1].content.len(), 1);
        assert_eq!(msgs[3].content.len(), 1);
        assert_eq!(msgs[3].content[0].as_text(), Some("钩子临时注入"));
    }

    /// 缓存缺失（防御路径）：回落到剥标记，且视觉元提示不随视图下发。
    #[test]
    fn missing_cache_falls_back_to_marker_and_drops_modality_hint() {
        let hint = build_modality_hint(&[img("a")]).expect("有图应返回提示块");
        let mut msgs = vec![user_msg(vec![hint, img("a"), ContentBlock::text("正文")])];

        assert_eq!(non_vision_view_of(&mut msgs, Some(0), None), 1);

        let text = text_of(&msgs[0]);
        assert_eq!(images_of(&msgs[0]), 0);
        assert!(text.contains("正文"));
        assert!(text.contains("曾含 1 张图片"));
        assert!(
            !text.contains("你已通过视觉通道直接收到"),
            "视觉元提示对无视觉档位是错的: {text}"
        );
    }

    /// 最后防线：缓存视图万一含图、或下标错位让视图落到别的消息上，任何消息都不会
    /// 保留原图。
    #[test]
    fn no_image_ever_leaks_even_with_a_tainted_view_or_stale_index() {
        // 视图本身被污染
        let tainted = vec![img("leak")];
        let mut msgs = vec![user_msg(vec![img("a"), ContentBlock::text("正文")])];
        non_vision_view_of(&mut msgs, Some(0), Some(&tainted));
        assert_eq!(images_of(&msgs[0]), 0, "被污染的视图不得把图带出去");
        assert!(text_of(&msgs[0]).contains("正文"), "非图内容保留");

        // 下标错位：视图不落在本回合用户消息上 → 该消息剥标记，图也不外发
        let view = vec![ContentBlock::text("视图")];
        let mut msgs = vec![
            user_msg(vec![img("a")]),
            user_msg(vec![img("b"), ContentBlock::text("本回合正文")]),
        ];
        non_vision_view_of(&mut msgs, Some(0), Some(&view));
        assert!(msgs.iter().all(|m| images_of(m) == 0));
        assert!(text_of(&msgs[1]).contains("本回合正文"));
    }
}
