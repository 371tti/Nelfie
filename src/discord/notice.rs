// Standard presentation belongs to Core. Keep authored embeds and conversation
// content intact, and leave arbitrary output out of voice announcements.
use crate::Reply;
use twilight_model::channel::message::Embed;
use twilight_util::builder::embed::{EmbedBuilder, EmbedFieldBuilder, EmbedFooterBuilder};

const BRAND: u32 = 0x5865f2;
const SUCCESS: u32 = 0x23a55a;
const ERROR: u32 = 0xed4245;
const WAITING: u32 = 0xefa535;

pub(super) fn card(title: &str, description: impl Into<String>) -> EmbedBuilder {
    EmbedBuilder::new()
        .title(title)
        .description(description)
        .color(BRAND)
        .footer(EmbedFooterBuilder::new("Nelfie"))
}

pub(super) fn reply(card: EmbedBuilder) -> Reply {
    Reply::Embed {
        embed: Box::new(card.build()),
        buttons: vec![],
    }
}

pub(crate) fn info(title: &str, text: &str) -> Reply {
    reply(card(title, text))
}

pub(super) fn error(text: impl Into<String>) -> Embed {
    card("Request Failed", text).color(ERROR).build()
}

pub(super) fn progress(text: String) -> Embed {
    card("In Progress", text).color(WAITING).build()
}

pub(crate) fn voice(
    vc: u64,
    channel: u64,
    announcements: bool,
    replies: bool,
    connected: bool,
) -> Reply {
    let mut status = if connected {
        card(
            "Already Connected",
            "読み上げ先を変更するには、一度退出してください。",
        )
    } else {
        card(
            "Joined Voice Channel",
            "投稿者ごとの話者設定と読み辞書を使って読み上げます。",
        )
        .color(SUCCESS)
    };
    for (name, value) in [
        ("Voice Channel", format!("<#{vc}>")),
        ("Text Channel", format!("<#{channel}>")),
        ("Bot Replies", if replies { "オン" } else { "オフ" }.into()),
        (
            "Announcements",
            if announcements { "オン" } else { "オフ" }.into(),
        ),
    ] {
        status = status.field(EmbedFieldBuilder::new(name, value).inline());
    }
    reply(status)
}

pub(super) fn subtext(display: &crate::runtime::DisplayHint) -> Option<&String> {
    match display.get() {
        Some(crate::runtime::Presentation::Subtext(text)) => Some(text),
        _ => None,
    }
}

// A system notice has its own opt-in and only reads its heading.
// Authored embeds (including errors and configuration panels) stay silent.
pub(super) fn spoken_reply<'a>(
    reply: &'a Reply,
    private: bool,
    heading: Option<&str>,
) -> Option<&'a str> {
    if private || heading.is_some() {
        return None;
    }
    match reply {
        Reply::Text(text) | Reply::Buttons { content: text, .. } => Some(text),
        Reply::Attachments(files) => files.first()?.caption.as_deref(),
        _ => None,
    }
}

// A failed invocation or private reply must not deliver a staged announcement.
pub(super) fn heading<'a>(
    reply: &Reply,
    display: &'a crate::runtime::DisplayHint,
) -> Option<&'a str> {
    let crate::runtime::Presentation::Notice(title) = display.get()? else {
        return None;
    };
    match reply {
        Reply::Text(_) | Reply::Buttons { .. } => Some(title),
        Reply::Embed { embed, .. } if embed.title.as_ref() == Some(title) => Some(title),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{DisplayHint, Presentation};
    #[test]
    fn only_explicit_public_headings_are_available_for_speech() {
        let display = DisplayHint::default();
        let reply = Reply::Text("個人設定の内容".into());
        assert_eq!(heading(&reply, &display), None);
        assert_eq!(spoken_reply(&reply, true, None), None);
        assert_eq!(
            spoken_reply(&Reply::Text("公開".into()), false, None),
            Some("公開")
        );
        assert_eq!(
            spoken_reply(&super::super::failure("失敗".into()), false, None),
            None
        );
        display
            .set(Presentation::Notice("Voice Updated".into()))
            .unwrap();
        assert_eq!(heading(&reply, &display), Some("Voice Updated"));
        assert_eq!(spoken_reply(&reply, false, heading(&reply, &display)), None);
        assert_eq!(
            heading(&super::super::failure("失敗".into()), &display),
            None
        );
    }
}
