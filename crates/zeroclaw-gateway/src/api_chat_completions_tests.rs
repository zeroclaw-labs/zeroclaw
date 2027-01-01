//! Pure helpers. The route itself is covered end to end by
//! `tests/chat_completions.rs`.

use super::*;

#[test]
fn unstreamed_tail_adds_only_what_the_client_lacks() {
    for (streamed, reply, tail) in [
        ("answer", "answer", ""),
        ("", "cached answer", "cached answer"),
        ("answer", "answer\n\nnotice", "\n\nnotice"),
        // Text streamed before a tool call is not part of the final reply.
        ("checking answer", "answer", ""),
        ("checking answer", "answer\n\nnotice", "\n\nnotice"),
        ("schöne", "schöne Grüße", " Grüße"),
        ("answer", "", ""),
    ] {
        assert_eq!(unstreamed_tail(streamed, reply), tail, "{streamed:?}");
    }
}

#[test]
fn request_context_is_removed_from_the_turn_it_came_with() {
    let context = render_request_context(&["be brief".to_string()]);
    let mut transcript = vec![
        ChatMessage::user("earlier"),
        ChatMessage::assistant("answer"),
        ChatMessage::user(format!("[time]\n\n{context}question")),
        ChatMessage::assistant(format!("you said {context}")),
    ];
    remove_request_context(&mut transcript, &context);
    assert_eq!(transcript[0].content, "earlier");
    assert_eq!(transcript[2].content, "[time]\n\nquestion");
    assert!(
        transcript[3].content.contains(&context),
        "the model's own words are left alone"
    );
}
