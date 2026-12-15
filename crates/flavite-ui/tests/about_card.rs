//! About card and Help-menu external links: the card opens through
//! `Message::AboutDialog`, closes through `DialogCancel`, and the Help
//! menu carries the community/website/issue entries launching their URLs
//! through `Message::OpenExternalUrl` (the same path the card's link
//! buttons use).

use flavite_ui::app::{App, Message};
use flavite_ui::workspace::tab_strip::{StripMenu, menu_entries};

fn url_of(message: &Option<Message>) -> String {
    match message {
        Some(Message::OpenExternalUrl(url)) => url.clone(),
        other => panic!("expected OpenExternalUrl, got {other:?}"),
    }
}

#[test]
fn help_menu_carries_external_links_and_about_opens_and_closes() {
    let root = tempfile::tempdir().expect("vault root");
    let mut app = App::boot_from_root(root.path().to_path_buf());
    let group = app
        .workspace
        .first_group()
        .expect("boot creates a default group");

    let entries = menu_entries(&app, group, StripMenu::Help);
    let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "About Flavite",
            "join the lexbyte community on discord",
            "Flavite website",
            "report an issue",
        ]
    );
    assert!(matches!(entries[0].action, Some(Message::AboutDialog)));
    assert_eq!(url_of(&entries[1].action), "https://discord.gg/5H2EYfHtN2");
    assert_eq!(url_of(&entries[2].action), "https://flavite.lexbytes.org");
    assert_eq!(
        url_of(&entries[3].action),
        "https://github.com/lexbity/flavite/issues"
    );

    let _task = app.update(Message::AboutDialog);
    let dialog = app.dialog.as_ref().expect("About dialog opens");
    assert_eq!(dialog.kind_name(), "about");
    assert_eq!(dialog.title(), "About Flavite");

    let _task = app.update(Message::DialogCancel);
    assert!(app.dialog.is_none(), "Close dismisses the About card");
}
