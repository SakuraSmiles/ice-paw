//! 模型能力的唯一读取入口。
//!
//! 「某个模型支持什么」的结论分两层（设计与落地顺序见 docs/model-capabilities-dynamic-design.md）：
//!
//! - **能力快照**（上层，第 1 步落地）：按模型配置（`model_profile_id`）存的本机实测 /
//!   使用中观察 / 平台目录。同一个模型名在不同端点、不同时间能力可以不同，所以结论认
//!   配置不认名字，并且带来源、带时间、会过期重测。
//! - **内置表**（下层，[`table`]）：随版本发布的先验，冷启动与离线时的保底。
//!
//! 调用点一律走这里，不直接读表——[`table`] 是本模块的私有子模块，外部 import 不到，
//! 单一入口由编译器保证。快照层插入时只改本模块和调用点手里的 `profile_id`，读取规则
//! 不在调用点重复。
//!
//! **当前是第 0 步**：快照层还没有，`profile_id` 不参与判定，每个函数都只查内置表，
//! 与迁移前直接读表逐字节等价（本模块测试 `equivalent_to_builtin_table_on_1000_inputs` 锁定）。
//! 调用点现在就把手里有的 `model_profile_id` 传进来，第 1 步不必再逐个改调用点。
//!
//! # 不变式
//!
//! 1. **读取零网络请求**：三个函数都是同步查表，签名里没有数据库连接和 HTTP 客户端。
//!    发消息的热路径不做探测——探测只在后台任务和回合的管道里发生。
//! 2. **保守默认**：拿不到证据的模型按不支持图片处理，绝不把图硬发给不收图的模型。
//! 3. **按当前档位取**：降级链换档后，视觉能力与输出上限按新档位的配置重算
//!    （`fallback_plan::ProfileFallbackResolver` 对每个档位各调一次这里）。

mod table;

pub use table::{utility_thinking, UtilityThinking};

/// 解析某个模型配置的有效视觉能力（图片是否直接发给模型）。
///
/// `agent_supports_vision` 非零 = 用户显式开启，最高优先；否则看 `profile_id` 对应的
/// 能力结论，没有结论就查内置表。
pub fn effective_vision(
    agent_supports_vision: i32,
    provider: &str,
    model: &str,
    profile_id: Option<&str>,
) -> bool {
    via_table(
        profile_id,
        table::effective_supports_vision(agent_supports_vision, provider, model),
    )
}

/// 上下文窗口默认值（token）。agent 行显式设置了 `context_window` 时调用方不会问到这里。
pub fn context_window(provider: &str, model: &str, profile_id: Option<&str>) -> Option<usize> {
    via_table(profile_id, table::default_context_window(provider, model))
}

/// 单轮最大输出的默认值（token，保守值）。调用方只抬不降。
pub fn max_output(provider: &str, model: &str, profile_id: Option<&str>) -> Option<usize> {
    via_table(
        profile_id,
        table::default_max_output_tokens(provider, model),
    )
}

/// 第 0 步：`profile_id` 不参与判定。
///
/// 第 1 步的快照层插在这里——`profile_id` 命中一条未过期的结论就用它，否则回落内置表。
fn via_table<T>(profile_id: Option<&str>, from_table: T) -> T {
    let _ = profile_id;
    from_table
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 确定性伪随机（LCG）：不引第三方依赖，失败可复现。
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }

        fn pick<'a, T>(&mut self, pool: &'a [T]) -> &'a T {
            let idx = (self.next() % pool.len() as u64) as usize;
            &pool[idx]
        }
    }

    const PROVIDERS: &[&str] = &[
        "",
        "openai",
        "glm",
        "glm-coding",
        "deepseek",
        "anthropic",
        "minimax",
        "custom",
        "ollama",
        "unknown-vendor",
    ];

    /// 命中内置表的、擦边的（provision / 旗舰不带 -flash）、未知的，各占一部分。
    const MODELS: &[&str] = &[
        "gpt-4o",
        "GPT-4o-mini",
        "gpt-4.1",
        "o3-mini",
        "claude-sonnet-4-20250514",
        "claude-3-5-sonnet",
        "claude-fable-5",
        "gemini-1.5-pro",
        "glm-4v",
        "GLM-5.3-Flash[1M]",
        "glm-5.3",
        "glm-5.2",
        "glm-5v-turbo",
        "qwen2-vl-72b",
        "MiniMax-M3",
        "MiniMax-M2",
        "deepseek-v4-pro",
        "deepseek-v4-flash",
        "deepseek-flash",
        "deepseek-v4-flash-vision-exp",
        "deepseek-vl-7b",
        "some-custom-llm",
        "provision-note",
        "",
    ];

    fn sample(i: usize) -> (i32, &'static str, String) {
        let mut rng = Lcg(0x5EED_2026_1218_u64.wrapping_add(i as u64));
        let flag = (rng.next() % 4) as i32 - 1; // -1 / 0 / 1 / 2（非零都算显式开）
        let provider = *rng.pick(PROVIDERS);
        let model = match rng.next() % 3 {
            0 => rng.pick(MODELS).to_uppercase(),
            _ => rng.pick(MODELS).to_string(),
        };
        (flag, provider, model)
    }

    /// 第 0 步的验收：随机 1000 组输入，经本模块与直接读内置表（迁移前的调用方式）
    /// 的输出完全相同。
    #[test]
    fn equivalent_to_builtin_table_on_1000_inputs() {
        for i in 0..1000 {
            let (flag, provider, model) = sample(i);
            assert_eq!(
                effective_vision(flag, provider, &model, None),
                table::effective_supports_vision(flag, provider, &model),
                "vision: flag={flag} provider={provider:?} model={model:?}"
            );
            assert_eq!(
                context_window(provider, &model, None),
                table::default_context_window(provider, &model),
                "window: provider={provider:?} model={model:?}"
            );
            assert_eq!(
                max_output(provider, &model, None),
                table::default_max_output_tokens(provider, &model),
                "output: provider={provider:?} model={model:?}"
            );
        }
    }

    /// 快照层落地前，传不传 `profile_id` 结果都一样——调用点现在就可以把真实的
    /// 模型配置 id 传进来。
    #[test]
    fn profile_id_does_not_change_result_in_step0() {
        for i in 0..300 {
            let (_, provider, model) = sample(i);
            for id in [None, Some(""), Some("profile-abc")] {
                assert_eq!(
                    effective_vision(0, provider, &model, id),
                    effective_vision(0, provider, &model, None),
                    "vision: provider={provider:?} model={model:?}"
                );
                assert_eq!(
                    context_window(provider, &model, id),
                    context_window(provider, &model, None),
                    "window: provider={provider:?} model={model:?}"
                );
                assert_eq!(
                    max_output(provider, &model, id),
                    max_output(provider, &model, None),
                    "output: provider={provider:?} model={model:?}"
                );
            }
        }
    }

    /// 保守默认与显式开关：未知模型按不支持处理；显式开启最高优先。
    #[test]
    fn unknown_model_is_text_only_unless_explicitly_enabled() {
        assert!(!effective_vision(0, "custom", "some-custom-llm", None));
        assert!(effective_vision(1, "custom", "some-custom-llm", None));
        assert_eq!(context_window("custom", "some-custom-llm", None), None);
        assert_eq!(max_output("custom", "some-custom-llm", None), None);
    }

    /// DeepSeek 条目修正（2026-12-18）经入口可见：官方端点上 Flash 系判支持，
    /// 第三方托管的同名维持保守，V4 Pro 不支持。
    #[test]
    fn deepseek_flash_is_vision_on_official_provider_only() {
        for model in ["deepseek-flash", "deepseek-v4-flash"] {
            assert!(effective_vision(0, "deepseek", model, None), "{model}");
            assert!(!effective_vision(0, "custom", model, None), "{model}");
        }
        assert!(!effective_vision(0, "deepseek", "deepseek-v4-pro", None));
        assert_eq!(
            context_window("deepseek", "deepseek-flash", None),
            Some(1_000_000)
        );
        assert_eq!(max_output("deepseek", "deepseek-flash", None), Some(32_768));
    }

    /// 辅助调用的思考开关原样转出（第 3 步才考虑动态化）。
    #[test]
    fn utility_thinking_is_passed_through() {
        assert_eq!(
            utility_thinking("glm", "glm-5.3"),
            UtilityThinking::LowEffort
        );
        assert_eq!(utility_thinking("glm", "glm-5.2"), UtilityThinking::Disabled);
        assert_eq!(utility_thinking("deepseek", "deepseek-flash"), UtilityThinking::None);
    }
}
