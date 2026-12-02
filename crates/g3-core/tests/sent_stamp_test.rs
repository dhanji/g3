//! A user turn must carry a wall-clock stamp the MODEL sees, while `content`
//! stays the user's own words (butler.app matches on it).
//!
//! Failure this guards (Dhanji, 2026-12-02): chats continued the next day
//! read as "still yesterday" — the only clock was the system prompt's
//! session-start `{{today}}`, so butler offered lunch at dinner time.

use chrono::{Duration, Utc};
use g3_core::ui_writer::NullUiWriter;
use g3_core::Agent;
use g3_providers::mock::{MockChunk, MockProvider, MockResponse};
use g3_providers::{MessageRole, ProviderRegistry, Usage};

fn text_response(text: &str) -> MockResponse {
    MockResponse::custom(
        vec![MockChunk::content(text), MockChunk::finished("end_turn")],
        Usage { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15, cache_creation_tokens: 0, cache_read_tokens: 0 },
    )
}

async fn agent(n: usize) -> (Agent<NullUiWriter>, MockProvider) {
    let mut provider = MockProvider::new();
    for i in 0..n {
        provider = provider.with_response(text_response(&format!("reply {i}")));
    }
    let handle = provider.clone();
    let mut registry = ProviderRegistry::new();
    registry.register(provider);
    let agent = Agent::new_for_test(g3_config::Config::default(), NullUiWriter, registry)
        .await
        .expect("agent");
    (agent, handle)
}

fn last_user_turn(agent: &Agent<NullUiWriter>) -> g3_providers::Message {
    agent
        .get_context_window()
        .conversation_history
        .iter()
        .rev()
        .find(|m| matches!(m.role, MessageRole::User) && m.tool_result_id.is_none())
        .cloned()
        .expect("a user turn")
}

#[tokio::test]
async fn a_new_turn_is_stamped_and_content_is_untouched() {
    let (mut agent, provider) = agent(1).await;
    agent.execute_task("is it lunch?", None, false).await.unwrap();

    let user = last_user_turn(&agent);
    assert_eq!(user.content, "is it lunch?", "content must stay the user's words");
    let stamp = user.sent_stamp.clone().expect("user turn must be stamped");
    assert!(stamp.starts_with("[sent "), "{stamp}");
    assert!(!stamp.contains("since"), "first turn has no previous message: {stamp}");

    // …and the stamp is on the message the provider actually received.
    let req = provider.get_requests().pop().expect("a request");
    let sent = req.messages.iter().rev().find(|m| matches!(m.role, MessageRole::User)).unwrap();
    assert_eq!(sent.text_for_model(), format!("{stamp}\nis it lunch?"));
}

#[tokio::test]
async fn a_turn_after_a_long_idle_states_the_gap() {
    let (mut agent, _provider) = agent(2).await;
    agent.execute_task("morning!", None, false).await.unwrap();

    // Pretend the whole conversation so far happened 14h ago (a next-day resume).
    let history = &mut agent.context_window_mut_for_test().conversation_history;
    for m in history.iter_mut() {
        m.created_at = Some(Utc::now() - Duration::hours(14) - Duration::minutes(5));
    }

    agent.execute_task("evening, back again", None, false).await.unwrap();
    let stamp = last_user_turn(&agent).sent_stamp.expect("stamped");
    assert!(stamp.contains("— 14h since the previous message"), "{stamp}");
}

#[tokio::test]
async fn tool_results_and_assistant_turns_are_never_stamped() {
    let (mut agent, _provider) = agent(1).await;
    agent.execute_task("hi", None, false).await.unwrap();
    for m in &agent.get_context_window().conversation_history {
        let is_user_turn = matches!(m.role, MessageRole::User) && m.tool_result_id.is_none();
        if !is_user_turn {
            assert!(m.sent_stamp.is_none(), "unexpected stamp on {:?}", m.role);
        }
    }
}
