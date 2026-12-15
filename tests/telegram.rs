use theobot::telegram::{command, split_message};

#[test]
fn commands_accept_slash_plain_words_and_bot_suffix() {
    assert_eq!(command("/status"), "status");
    assert_eq!(command("/Status@TheoBot"), "status");
    assert_eq!(command("stato"), "status");
    assert_eq!(command("container"), "app");
    assert_eq!(command("/aggiorna"), "aggiorna");
    assert_eq!(command("storico"), "storico");
    assert_eq!(command("/start"), "help");
    // /controlla was removed on purpose and must stay unknown.
    assert_eq!(command("/controlla"), "");
    assert_eq!(command("ciao"), "");
}

#[test]
fn long_messages_split_on_utf16_limit() {
    let text = "🟢".repeat(3000);
    let parts = split_message(&text, 3500);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts.concat(), text);
}
