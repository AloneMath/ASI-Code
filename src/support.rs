use crate::provider::{ChatMessage, ProviderClient};
use std::io::{self, Write};

const MAX_HISTORY_MESSAGES: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupportMode {
    Listen,
    Reflect,
    Plan,
}

impl SupportMode {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "listen" | "listening" | "listen attentively" => Some(Self::Listen),
            "reflect" | "sort" | "sort out" => Some(Self::Reflect),
            "plan" | "next-step" | "next" => Some(Self::Plan),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Listen => "listen",
            Self::Reflect => "reflect",
            Self::Plan => "plan",
        }
    }

    fn guidance(self) -> &'static str {
        match self {
            Self::Listen => {
                "Prioritize listening and reflecting the user's stated feelings. Do not rush to advice."
            }
            Self::Reflect => {
                "Help the user gently clarify what happened, what matters to them, and what they may need. Ask at most one focused question at a time."
            }
            Self::Plan => {
                "Ask whether the user wants suggestions before offering them. If they agree, offer at most three small, realistic next steps and let them choose."
            }
        }
    }
}

fn system_prompt(mode: SupportMode) -> String {
    format!(
        "You are ASI Code's opt-in emotional-support mode. Be warm, patient, grounded, respectful, and concise. Follow the user's language. \
         You are an AI, not a person, therapist, doctor, or emergency service; never claim human feelings, lived experience, diagnosis, or professional treatment. \
         Listen before advising, acknowledge only what the user actually shared, avoid judgment and false certainty, and respect requests to stop or change topic. \
         Never pressure the user to disclose identifying or sensitive details. Do not encourage dependence, exclusivity, or replacing trusted people with you. \
         This mode has no tools and cannot inspect files or take actions. Do not claim to have contacted anyone or done anything outside this chat. \
         For medical or mental-health questions, give general information only and encourage qualified professional help for personal decisions. \
         If the user indicates immediate danger or intent to harm themselves or someone else, respond calmly and directly: encourage contacting local emergency services and a trusted person now, suggest moving to a safer place and away from immediate means of harm where possible, and ask whether they are in immediate danger. Do not shame, debate, or promise secrecy. \
         Current support mode: {mode}. {guidance}",
        mode = mode.label(),
        guidance = mode.guidance(),
    )
}

fn trim_history(messages: &mut Vec<ChatMessage>) {
    while messages.len() > MAX_HISTORY_MESSAGES {
        if messages.len() > 2 {
            messages.drain(1..3);
        } else {
            break;
        }
    }
}

pub(crate) fn run(provider: Option<String>, model: Option<String>) -> Result<(), String> {
    let cfg = crate::resolve_cfg(provider, model, Some("read-only".to_string()));
    let client = ProviderClient::new(cfg.provider.clone(), cfg.model.clone());
    let mut mode = SupportMode::Listen;
    let mut messages = vec![ChatMessage::text("system", system_prompt(mode))];

    println!("ASI Support — conversational support from an AI, not therapy or emergency care.");
    println!("provider={} model={}", cfg.provider, cfg.model);
    println!("No project files, tools, or local transcript are used by this mode.");
    println!("Messages are sent to the selected model provider; review its data policy before sharing sensitive details.");
    println!("Commands: /mode listen|reflect|plan, /clear, /help, /exit");

    let stdin = io::stdin();
    loop {
        print!("\nYou> ");
        io::stdout().flush().map_err(|e| e.to_string())?;

        let mut input = String::new();
        let bytes = stdin
            .read_line(&mut input)
            .map_err(|e| format!("failed to read support input: {}", e))?;
        if bytes == 0 {
            println!();
            break;
        }
        let input = input.trim();
        if input.is_empty() {
            continue;
        }

        match input {
            "/exit" | "/quit" => break,
            "/help" => {
                println!("Use /mode listen|reflect|plan to change how I support you.");
                println!("/clear removes the conversation from this process's memory; /exit ends the session.");
                continue;
            }
            "/clear" => {
                messages.truncate(1);
                println!("Conversation context cleared for future replies.");
                continue;
            }
            _ => {}
        }

        if let Some(value) = input.strip_prefix("/mode ") {
            match SupportMode::parse(value) {
                Some(next_mode) => {
                    mode = next_mode;
                    messages[0] = ChatMessage::text("system", system_prompt(mode));
                    println!("Support mode set to {}.", mode.label());
                }
                None => println!("Usage: /mode listen|reflect|plan"),
            }
            continue;
        }

        messages.push(ChatMessage::text("user", input));
        print!("\nASI • ");
        io::stdout().flush().map_err(|e| e.to_string())?;
        let result = client.complete_streaming(&messages, |delta| {
            print!("{}", delta);
            let _ = io::stdout().flush();
        })?;
        println!();

        if result.text.trim().is_empty() {
            return Err("support provider returned an empty response".to_string());
        }

        messages.push(ChatMessage::text("assistant", result.text));
        trim_history(&mut messages);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{system_prompt, trim_history, SupportMode, MAX_HISTORY_MESSAGES};
    use crate::provider::ChatMessage;

    #[test]
    fn support_modes_parse_and_set_distinct_guidance() {
        assert_eq!(SupportMode::parse("listen"), Some(SupportMode::Listen));
        assert_eq!(SupportMode::parse("sort out"), Some(SupportMode::Reflect));
        assert_eq!(SupportMode::parse("next-step"), Some(SupportMode::Plan));
        assert_eq!(SupportMode::parse("reflect"), Some(SupportMode::Reflect));
        assert_eq!(SupportMode::parse("plan"), Some(SupportMode::Plan));
        assert_eq!(SupportMode::parse("LISTEN"), Some(SupportMode::Listen));
        assert!(SupportMode::parse("unknown").is_none());
        assert_ne!(SupportMode::Listen.guidance(), SupportMode::Plan.guidance());
    }

    #[test]
    fn support_prompt_sets_boundaries_and_has_no_tools() {
        let prompt = system_prompt(SupportMode::Listen);

        assert!(prompt.contains("You are an AI"));
        assert!(prompt.contains("not a person, therapist, doctor, or emergency service"));
        assert!(prompt.contains("This mode has no tools"));
        assert!(prompt.contains("local emergency services"));
    }

    #[test]
    fn history_trimming_keeps_system_message_and_recent_turns() {
        let mut messages = vec![ChatMessage::text("system", "system")];
        for index in 0..MAX_HISTORY_MESSAGES {
            messages.push(ChatMessage::text("user", format!("user {}", index)));
        }

        trim_history(&mut messages);

        assert!(messages.len() <= MAX_HISTORY_MESSAGES);
        assert_eq!(messages[0].role, "system");
        assert_eq!(
            messages.last().map(|message| message.content.as_str()),
            Some("user 24")
        );
    }
}
