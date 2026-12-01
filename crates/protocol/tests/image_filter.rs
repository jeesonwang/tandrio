use protocol::{ConversationItem, ImageRef, ToolResultItem, UserItem};

const USER_OMITTED: &str = "(image omitted: model does not support images)";
const TOOL_OMITTED: &str = "(tool image omitted: model does not support images)";

fn user_with_images(content: &str, paths: &[&str]) -> ConversationItem {
    ConversationItem::User(UserItem {
        client_message: None,
        content: content.into(),
        images: paths.iter().copied().map(ImageRef::path).collect(),
        prompt_index: Some(7),
        skill_invocation: None,
        created_at: None,
        interjection: false,
        user_authored_text: None,
    })
}

fn tool_with_images(content: &str, paths: &[&str]) -> ConversationItem {
    ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: "call-1".into(),
        content: content.into(),
        images: paths.iter().copied().map(ImageRef::path).collect(),
        ok: Some(true),
        display: None,
        outcome: None,
        control: None,
    })
}

#[test]
fn filter_images_for_model() {
    let original = vec![
        ConversationItem::system("sys"),
        user_with_images("look", &["/tmp/a.png", "/tmp/b.png"]),
        ConversationItem::assistant("ok", vec![]),
        tool_with_images("saw", &["/tmp/c.png", "/tmp/d.png"]),
        user_with_images("", &["/tmp/e.png"]),
        tool_with_images("", &["/tmp/f.png"]),
        ConversationItem::user("plain"),
    ];
    let snapshot = original.clone();

    let denied = protocol::filter_images_for_model(&original, false);
    assert!(denied.omitted);
    assert_eq!(original, snapshot, "filter must not mutate the input slice");

    assert_eq!(denied.items.len(), original.len());
    assert_eq!(denied.items[0], ConversationItem::system("sys"));
    match &denied.items[1] {
        ConversationItem::User(user) => {
            assert_eq!(user.content, format!("look\n{USER_OMITTED}"));
            assert!(user.images.is_empty());
            assert_eq!(user.prompt_index, Some(7));
            assert_eq!(user.content.matches(USER_OMITTED).count(), 1);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        &denied.items[2],
        ConversationItem::Assistant(assistant) if assistant.content == "ok"
    ));
    match &denied.items[3] {
        ConversationItem::ToolResult(result) => {
            assert_eq!(result.content, format!("saw\n{TOOL_OMITTED}"));
            assert!(result.images.is_empty());
            assert_eq!(result.tool_call_id, "call-1");
            assert_eq!(result.ok, Some(true));
            assert_eq!(result.content.matches(TOOL_OMITTED).count(), 1);
        }
        other => panic!("{other:?}"),
    }
    match &denied.items[4] {
        ConversationItem::User(user) => {
            assert_eq!(user.content, USER_OMITTED);
            assert!(user.images.is_empty());
        }
        other => panic!("{other:?}"),
    }
    match &denied.items[5] {
        ConversationItem::ToolResult(result) => {
            assert_eq!(result.content, TOOL_OMITTED);
            assert!(result.images.is_empty());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(denied.items[6], ConversationItem::user("plain"));

    let kept = protocol::filter_images_for_model(&original, true);
    assert!(!kept.omitted);
    assert_eq!(kept.items, original);
    match &kept.items[1] {
        ConversationItem::User(user) => assert_eq!(user.images.len(), 2),
        other => panic!("{other:?}"),
    }

    let text_only = protocol::filter_images_for_model(&[ConversationItem::user("hi")], false);
    assert!(!text_only.omitted);
    assert_eq!(text_only.items, vec![ConversationItem::user("hi")]);
}
