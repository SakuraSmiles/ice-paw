use super::*;

#[test]
fn every_unmentioned_request_uses_router_even_without_members() {
    for members in [
        vec![],
        vec!["former-coordinator".into()],
        vec!["a".into(), "b".into()],
    ] {
        let (route, notes) = route_user_message(&[], &members);
        assert_eq!(route, ChannelRoute::Router);
        assert_eq!(notes, RouteNotes::default());
    }
}

#[test]
fn explicit_mentions_keep_user_order_and_never_add_a_coordinator() {
    let (route, notes) = route_user_message(
        &["b".into(), "a".into(), "b".into()],
        &["a".into(), "b".into(), "former-coordinator".into()],
    );
    assert_eq!(route, ChannelRoute::Members(vec!["b".into(), "a".into()]));
    assert_eq!(notes, RouteNotes::default());
}

#[test]
fn invalid_mentions_use_router_while_valid_targets_remain_explicit() {
    let (route, notes) = route_user_message(&["ghost".into()], &["member".into()]);
    assert_eq!(route, ChannelRoute::Router);
    assert_eq!(notes.non_member, 1);

    let (route, notes) = route_user_message(&["ghost".into(), "member".into()], &["member".into()]);
    assert_eq!(route, ChannelRoute::Members(vec!["member".into()]));
    assert_eq!(notes.non_member, 1);
}

#[test]
fn explicit_member_batch_is_bounded() {
    let mentions: Vec<String> = (0..8).map(|i| format!("m{i}")).collect();
    let (route, notes) = route_user_message(&mentions, &mentions);
    assert_eq!(
        route,
        ChannelRoute::Members(mentions[..MAX_MENTIONS_PER_MSG].to_vec())
    );
    assert_eq!(notes.truncated, 8 - MAX_MENTIONS_PER_MSG);
}

fn members_fixture() -> Vec<(String, String)> {
    vec![
        ("agent-zhang".into(), "张三".into()),
        ("agent-zhangf".into(), "张三丰".into()),
        ("agent-li".into(), "李四".into()),
    ]
}

#[test]
fn user_mentions_match_longest_name_and_preserve_order() {
    let parsed = parse_agent_mentions("@张三丰 @李四 @张三丰 @张三", &members_fixture(), None);
    assert_eq!(parsed, vec!["agent-zhangf", "agent-li", "agent-zhang"]);
}

#[test]
fn user_mentions_ignore_email_nonmembers_and_ambiguous_names() {
    assert!(parse_agent_mentions("someone@李四 @不存在", &members_fixture(), None).is_empty());
    let members = vec![
        ("a1".into(), "同名".into()),
        ("a2".into(), "同名".into()),
        ("b".into(), "李四".into()),
    ];
    assert_eq!(parse_agent_mentions("@同名 @李四", &members, None), ["b"]);
}

#[test]
fn member_brief_describes_router_ownership_and_no_automatic_reply_mentions() {
    let single = ContentBlock::join_text(&compose_channel_brief(1, "Alice、Bob"));
    assert!(single.contains("用户 @了你"));
    assert!(single.contains("频道成员：Alice、Bob"));
    assert!(single.contains("协作任务由 Router 分派"));
    assert!(single.contains("不会自动唤醒其他成员"));
    assert!(!single.contains("统筹"));
    let multiple = ContentBlock::join_text(&compose_channel_brief(3, "Alice、Bob"));
    assert!(multiple.contains("3 条新消息") && multiple.contains("递进指示"));
}

#[test]
fn only_preselected_user_targets_can_run_after_a_member_finishes() {
    let mut runtime = ChannelRuntime {
        head_msg_id: Some("user-request".into()),
        pending: VecDeque::from([
            Hop {
                agent_id: "Alice".into(),
            },
            Hop {
                agent_id: "Bob".into(),
            },
        ]),
        ..Default::default()
    };
    let NextStep::Go {
        hop,
        head,
        hop_index,
        chain_remaining,
    } = next_explicit_member(&mut runtime)
    else {
        panic!("expected first user-selected member");
    };
    assert_eq!(hop.agent_id, "Alice");
    assert_eq!(head, "user-request");
    assert_eq!((hop_index, chain_remaining), (1, 1));
    runtime.current.take();

    let NextStep::Go {
        hop,
        hop_index,
        chain_remaining,
        ..
    } = next_explicit_member(&mut runtime)
    else {
        panic!("expected second user-selected member");
    };
    assert_eq!(hop.agent_id, "Bob");
    assert_eq!((hop_index, chain_remaining), (2, 0));
    assert!(matches!(
        next_explicit_member(&mut runtime),
        NextStep::Stop { finish: false }
    ));
    runtime.current.take();
    assert!(matches!(
        next_explicit_member(&mut runtime),
        NextStep::Stop { finish: true }
    ));
    assert_eq!(runtime.turns_taken, 2);
}
