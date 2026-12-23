use pico_gateway::{
    chunk_text, parse_command, utf16_len, Command, GoalAction, TaskAction, TELEGRAM_MAX_UTF16,
};

#[test]
fn parses_all_supported_commands() {
    assert_eq!(parse_command("/status"), Some(Command::Status));
    assert_eq!(parse_command("/cancel"), Some(Command::Cancel));
    assert_eq!(parse_command("/new"), Some(Command::New));
    assert_eq!(parse_command("/help"), Some(Command::Help));
    assert_eq!(parse_command("/compact"), Some(Command::Compact));
    assert_eq!(
        parse_command("/memory search pve"),
        Some(Command::Memory {
            args: "search pve".to_string()
        })
    );
    assert_eq!(
        parse_command("/skills list"),
        Some(Command::Skills {
            args: "list".to_string()
        })
    );
    assert_eq!(
        parse_command("/resume"),
        Some(Command::Resume { session: None })
    );
    assert_eq!(
        parse_command("/resume sess-42"),
        Some(Command::Resume {
            session: Some("sess-42".to_string())
        })
    );
    assert_eq!(parse_command("/status@my_pico_bot"), Some(Command::Status));
    assert_eq!(
        parse_command("  /resume@my_pico_bot abc 123 "),
        Some(Command::Resume {
            session: Some("abc 123".to_string())
        })
    );
    assert_eq!(parse_command("/HELP"), Some(Command::Help));
    assert_eq!(
        parse_command("/verbose"),
        Some(Command::Verbose { mode: None })
    );
    assert_eq!(
        parse_command("/VERBOSE Tools"),
        Some(Command::Verbose {
            mode: Some("tools".to_string())
        })
    );
    assert_eq!(
        parse_command("/streaming@my_pico_bot off"),
        Some(Command::Streaming {
            mode: Some("off".to_string())
        })
    );
    assert_eq!(
        parse_command("/streaming"),
        Some(Command::Streaming { mode: None })
    );
    assert_eq!(
        parse_command("/unknown arg"),
        Some(Command::Unknown("unknown".to_string()))
    );
    assert_eq!(
        parse_command("/background  summarize disk "),
        Some(Command::Background {
            prompt: "summarize disk".to_string()
        })
    );
    assert_eq!(
        parse_command("/btw@my_pico_bot what is 6*7?"),
        Some(Command::Btw {
            question: "what is 6*7?".to_string()
        })
    );
    assert_eq!(
        parse_command("/task status task-1"),
        Some(Command::Task {
            action: TaskAction::Status {
                id: Some("task-1".to_string())
            }
        })
    );
    assert_eq!(
        parse_command("/task"),
        Some(Command::Task {
            action: TaskAction::Status { id: None }
        })
    );
    assert_eq!(
        parse_command("/task stop task-1"),
        Some(Command::Task {
            action: TaskAction::Stop {
                id: "task-1".to_string()
            }
        })
    );
    assert_eq!(
        parse_command("/task resume task-1"),
        Some(Command::Task {
            action: TaskAction::Resume {
                id: "task-1".to_string()
            }
        })
    );
    assert_eq!(
        parse_command("/task stop"),
        Some(Command::Unknown("task".to_string()))
    );
    assert_eq!(
        parse_command("/goal"),
        Some(Command::Goal {
            action: GoalAction::Status
        })
    );
    assert_eq!(
        parse_command("/goal set Ship docs | tests pass | README updated"),
        Some(Command::Goal {
            action: GoalAction::Set {
                objective: "Ship docs".to_string(),
                criteria: vec!["tests pass".to_string(), "README updated".to_string()],
            }
        })
    );
    assert_eq!(
        parse_command("/goal pause"),
        Some(Command::Goal {
            action: GoalAction::Pause
        })
    );
    assert_eq!(
        parse_command("/goal resume"),
        Some(Command::Goal {
            action: GoalAction::Resume
        })
    );
    assert_eq!(
        parse_command("/goal clear"),
        Some(Command::Goal {
            action: GoalAction::Clear
        })
    );
    // Explicit criteria are required for /goal set.
    assert_eq!(
        parse_command("/goal set only objective"),
        Some(Command::Unknown("goal".to_string()))
    );
    assert_eq!(
        parse_command("/goal bogus"),
        Some(Command::Unknown("goal".to_string()))
    );
}

#[test]
fn plain_text_is_not_a_command() {
    assert_eq!(parse_command("hello /status"), None);
    assert_eq!(parse_command(""), None);
    assert_eq!(parse_command("/"), None);
    assert_eq!(parse_command("   "), None);
}

#[test]
fn utf16_length_counts_emoji_as_two() {
    assert_eq!(utf16_len("abc"), 3);
    assert_eq!(utf16_len("漢字"), 2);
    assert_eq!(utf16_len("😀"), 2);
    assert_eq!(utf16_len("a😀b"), 4);
}

#[test]
fn emoji_at_4096_boundary_splits_on_char_boundary() {
    let mut text = "a".repeat(4095);
    text.push('😀');
    let chunks = chunk_text(&text, TELEGRAM_MAX_UTF16);
    assert_eq!(chunks.len(), 2);
    assert_eq!(utf16_len(&chunks[0]), 4095);
    assert_eq!(chunks[1], "😀");
    assert_eq!(utf16_len(&chunks[1]), 2);
    assert_eq!(chunks.concat(), text);
    assert!(chunks.iter().all(|c| utf16_len(c) <= 4096));
}

#[test]
fn cjk_text_splits_at_limit_without_breaking_chars() {
    let text = "漢".repeat(4097);
    let chunks = chunk_text(&text, TELEGRAM_MAX_UTF16);
    assert_eq!(chunks.len(), 2);
    assert_eq!(utf16_len(&chunks[0]), 4096);
    assert_eq!(utf16_len(&chunks[1]), 1);
    assert_eq!(chunks.concat(), text);
    // Byte length differs from UTF-16 count; still within the limit in units.
    assert!(chunks[0].len() > 4096);
}

#[test]
fn mixed_emoji_and_ascii_respect_small_limits() {
    let text = "a😀b😀c";
    let chunks = chunk_text(text, 4);
    assert_eq!(chunks, vec!["a😀b".to_string(), "😀c".to_string()]);
    for c in &chunks {
        assert!(utf16_len(c) <= 4);
    }
    assert_eq!(chunks.concat(), text);
}

#[test]
fn chunk_limit_is_clamped_and_empty_text_yields_no_chunks() {
    assert!(chunk_text("", 4096).is_empty());
    let text = "x".repeat(5000);
    let chunks = chunk_text(&text, 99_999);
    assert_eq!(chunks.len(), 2);
    assert_eq!(utf16_len(&chunks[0]), 4096);
    assert_eq!(utf16_len(&chunks[1]), 904);
    let zero = chunk_text("😀", 0);
    assert_eq!(zero, vec!["😀".to_string()]);
}

#[test]
fn every_char_survives_round_trip_over_long_unicode() {
    let text = "漢😀a".repeat(3000);
    let chunks = chunk_text(&text, 4096);
    assert!(!chunks.is_empty());
    assert!(chunks.iter().all(|c| utf16_len(c) <= 4096));
    assert_eq!(chunks.concat(), text);
    assert!(chunks.iter().all(|c| !c.is_empty()));
}
