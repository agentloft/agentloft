//! The next message, guessed: after each completed turn the empty composer
//! offers what the user will likely send next (`threads.suggest_next`).
//!
//! An agent that offers one itself is listened to first (Claude Code's
//! prompt suggestions, `HarnessEvent::PromptSuggestion`). When it stays
//! silent for [`NATIVE_WAIT`] (it skips a conversation's first turns, and
//! those where it sees nothing obvious), and for agents without any, the
//! thread's agent is asked once with the last exchange, the way thread titles
//! are written: Claude on Haiku, others on the thread's model at low effort.

use loft_protocol::HarnessId;
use std::time::Duration;

/// How long after a turn the agent's own suggestion may take. Claude's came
/// within 1.5 s of the result (2.1.358).
pub(crate) const NATIVE_WAIT: Duration = Duration::from_secs(5);

/// Whether the agent offers the next message by itself.
pub(crate) fn native(harness: &HarnessId) -> bool {
    harness.as_str() == HarnessId::CLAUDE
}

/// How much of the user's message the model sees.
const MAX_PROMPT_CHARS: usize = 2_000;
/// How much of the agent's reply (its end, where it says what's left).
const MAX_REPLY_CHARS: usize = 4_000;
/// A longer answer is not a message someone would type next.
const MAX_CHARS: usize = 300;

/// The model's role (Claude's system prompt). Without it Haiku answered as
/// the agent it is: "Did it open okay? Can you play the full 60 seconds?"
/// offered as the user's next message.
pub(crate) const SYSTEM: &str = "You predict the next message a person will send to their coding agent, for the autocomplete of a chat app. You never talk to the person and never write as the agent.";

/// Comes after the exchange: what is read last is what the model follows.
/// A reply that ends with a question comes first, with examples: told only to
/// "answer it", Haiku gave the agent's own question back about one time in ten
/// ("Should I release it now, or wait?").
const PROMPT: &str = "Write the next message this person will send to the agent. The person decides and gives instructions; the agent does the work, reports back and asks for decisions. Write in the person's voice, never the agent's.

If the agent's reply asks the person something, the message is their answer, not the question again: pick what they most likely want and say it as a decision.
- Agent: \"Want me to add tests?\" Person: \"yes, add tests\"
- Agent: \"Should I deploy now, or wait for the review?\" Person: \"deploy it now\"
- Agent: \"Which port should it use?\" Person: \"use 8080\"

Otherwise it asks the agent for something new: a follow-up the agent mentioned, a check of its work, or the obvious next step, like \"now make it faster\". Don't ask about something the reply already answers.

Write it the way this person writes: short (usually under 12 words), concrete, in their language. Reply with the message only: no quotes, no label, no explanation. If there is no clear next step, reply with nothing at all.";

/// Agents the core can ask for a one-off answer (`Core::ask_once`).
pub(crate) fn can_ask(harness: &HarnessId) -> bool {
    matches!(
        harness.as_str(),
        HarnessId::CLAUDE
            | HarnessId::CODEX
            | HarnessId::OPENCODE
            | HarnessId::ANTIGRAVITY
            | HarnessId::KIRO
    )
}

/// The model to ask with: a small one for Claude, the thread's own for
/// the others (Codex's catalog changes too often to name a small one).
pub(crate) fn model(harness: &HarnessId, thread_model: Option<&str>) -> Option<String> {
    match harness.as_str() {
        HarnessId::CLAUDE => Some("haiku".to_owned()),
        _ => thread_model.map(str::to_owned),
    }
}

/// The question for a turn that began with `prompt` and ended with `reply`.
pub(crate) fn prompt(prompt: &str, reply: &str) -> String {
    let prompt: String = prompt.trim().chars().take(MAX_PROMPT_CHARS).collect();
    let reply = reply.trim();
    let skip = reply.chars().count().saturating_sub(MAX_REPLY_CHARS);
    let reply: String = reply.chars().skip(skip).collect();
    let cut = if skip > 0 { "…" } else { "" };
    let prompt = if prompt.is_empty() {
        "(the agent went on by itself)"
    } else {
        &prompt
    };
    format!(
        "Here is the last exchange between a person and the coding agent working for them.\n\n<user>\n{prompt}\n</user>\n\n<agent>\n{cut}{reply}\n</agent>\n\n{PROMPT}"
    )
}

/// How the agent speaks to the person, never the other way round. A
/// suggestion that starts like this is the agent's question given back.
const AGENT_OPENINGS: &[&str] = &[
    "want me to",
    "do you want me to",
    "would you like",
    "should i ",
    "shall i ",
    "let me know if",
    "did that work for you",
];

/// The suggestion in an agent's reply, without quotes or a label; `None`
/// when it gave none or something no one would type.
pub(crate) fn clean(reply: &str) -> Option<String> {
    let text = reply.trim();
    let lower = text.to_lowercase();
    let text = ["suggestion:", "next message:", "user:", "message:"]
        .iter()
        .find_map(|label| lower.starts_with(label).then(|| &text[label.len()..]))
        .unwrap_or(text)
        .trim();
    let text = match (text.chars().next(), text.chars().last()) {
        (Some(a), Some(b))
            if text.chars().count() >= 2
                && matches!((a, b), ('"', '"') | ('\'', '\'') | ('`', '`') | ('“', '”')) =>
        {
            text[a.len_utf8()..text.len() - b.len_utf8()].trim()
        }
        _ => text,
    };
    let lower = text.to_lowercase();
    if AGENT_OPENINGS.iter().any(|o| lower.starts_with(o)) {
        return None;
    }
    if text.is_empty()
        || text.chars().count() > MAX_CHARS
        || matches!(
            lower.trim_end_matches('.'),
            "none" | "nothing" | "n/a" | "(nothing)" | "(none)" | "done"
        )
    {
        return None;
    }
    Some(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_replies() {
        assert_eq!(clean("Run the tests\n").as_deref(), Some("Run the tests"));
        assert_eq!(
            clean("\"Please add a test for the flag.\"").as_deref(),
            Some("Please add a test for the flag.")
        );
        assert_eq!(
            clean("Suggestion: commit this").as_deref(),
            Some("commit this")
        );
        assert_eq!(clean("  "), None);
        assert_eq!(clean("Nothing."), None);
        assert_eq!(clean("\"\""), None);
        assert_eq!(clean(&"word ".repeat(80)), None);
        // A suggestion may span lines (a list of follow-ups, say).
        assert_eq!(
            clean("Do both:\n- a\n- b").as_deref(),
            Some("Do both:\n- a\n- b")
        );
    }

    #[test]
    fn the_agents_own_question_is_not_a_suggestion() {
        for echoed in [
            "Want me to release it as 0.0.15 now, or hold it for more fixes?",
            "\"Should I release it now as 0.0.15, or wait?\"",
            "Would you like me to push it?",
        ] {
            assert_eq!(clean(echoed), None, "{echoed}");
        }
        for asked in [
            "yes, release it as 0.0.15 now",
            "I want you to push it",
            "Can you push it and check CI?",
        ] {
            assert_eq!(clean(asked).as_deref(), Some(asked));
        }
    }

    #[test]
    fn prompt_has_the_exchange_and_the_end_of_a_long_reply() {
        let p = prompt("  add a --verbose flag ", "Added it. No tests yet.");
        assert!(p.contains("<user>\nadd a --verbose flag\n</user>"));
        assert!(p.contains("<agent>\nAdded it. No tests yet.\n</agent>\n\n"));
        assert!(p.ends_with(PROMPT));
        let long = format!("{}THE END", "x".repeat(10_000));
        let p = prompt("", &long);
        assert!(p.contains("(the agent went on by itself)"));
        assert!(p.contains("<agent>\n…") && p.contains("THE END\n</agent>"));
        assert!(p.len() < 6_000);
    }

    #[test]
    fn asks_agents_with_one_off_answers() {
        let codex = HarnessId(HarnessId::CODEX.into());
        for id in [
            HarnessId::CLAUDE,
            HarnessId::CODEX,
            HarnessId::OPENCODE,
            HarnessId::ANTIGRAVITY,
            HarnessId::KIRO,
        ] {
            assert!(can_ask(&HarnessId(id.into())), "{id}");
        }
        assert!(native(&HarnessId::claude()) && !native(&codex));
        assert!(!can_ask(&HarnessId(HarnessId::FAKE.into())));
        assert_eq!(
            model(&HarnessId::claude(), Some("opus")).as_deref(),
            Some("haiku")
        );
        assert_eq!(model(&codex, Some("gpt-x")).as_deref(), Some("gpt-x"));
        assert_eq!(model(&codex, None), None);
    }
}
