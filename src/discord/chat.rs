use super::{Client, Component, Embed, Reply, attachments, expressions, notice};
use crate::{App, app::Turn, services::UserError};
use anyhow::Result;
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use twilight_model::{
    channel::{
        Message,
        message::{AllowedMentions, MessageFlags, MessageType},
    },
    id::{
        Id,
        marker::{ChannelMarker, MessageMarker},
    },
    user::User,
};

pub(super) fn author(user: &User, nick: Option<&str>) -> serde_json::Value {
    json!({"user":format!("<@{}>", user.id), "username":user.name,
        "display":nick.or(user.global_name.as_deref()).unwrap_or(&user.name)})
}

fn message_link(guild: u64, message: &Message) -> String {
    format!(
        "https://discord.com/channels/{guild}/{}/{}",
        message.channel_id, message.id
    )
}

// A reply can reference an old Discord message or a file with only a caption.
// Keep quoted examples and other Markdown subtext in the answer itself.
fn answer_text(content: &str) -> &str {
    let (body, last) = content.rsplit_once('\n').unwrap_or(("", content));
    let timing = last
        .strip_prefix("-# model: ")
        .and_then(|s| s.rsplit_once(" time: "))
        .or_else(|| {
            last.strip_prefix("-# モデル ")
                .and_then(|s| s.rsplit_once("  ·  応答 "))
        });
    if timing
        .and_then(|(_, time)| time.strip_suffix(" ms"))
        .is_some_and(|ms| ms.parse::<u64>().is_ok())
    {
        body
    } else {
        content
    }
}

pub(super) fn incoming(guild: u64, bot: u64, msg: &Message, collect: bool) -> Option<Turn> {
    if msg.author.id.get() == bot
        || !matches!(msg.kind, MessageType::Regular | MessageType::Reply)
        || msg
            .flags
            .is_some_and(|f| f.contains(MessageFlags::EPHEMERAL))
    {
        return None;
    }
    let parent = msg.referenced_message.as_deref().filter(|p| {
        msg.kind == MessageType::Reply
            && p.channel_id == msg.channel_id
            && p.guild_id.is_none_or(|id| id.get() == guild)
            && !p.flags.is_some_and(|f| f.contains(MessageFlags::EPHEMERAL))
            // Public command responses are sent through the application's webhook.
            // Never accept an arbitrary webhook as a reply source.
            && p.webhook_id.is_none_or(|webhook| {
                p.author.bot
                    && p.author.id.get() == bot
                    && webhook.get() == bot
                    && p.application_id.is_some_and(|id| id.get() == bot)
            })
    });
    let reply = parent.is_some_and(|p| p.author.id.get() == bot);
    let mentioned = msg.mentions.iter().any(|u| u.id.get() == bot);
    if !collect && !reply && !mentioned {
        return None;
    }
    let text = msg
        .content
        .replace(&format!("<@{bot}>"), "")
        .replace(&format!("<@!{bot}>"), "");
    let explicit = mentioned && text != msg.content;
    let passive = msg.author.bot || msg.webhook_id.is_some() || (!reply && !explicit);
    if passive && !collect {
        return None;
    }
    let text = if passive {
        msg.content.trim()
    } else {
        text.trim()
    };
    let reply_images: Vec<_> = parent
        .into_iter()
        .flat_map(|p| &p.attachments)
        .filter(|file| !file.ephemeral)
        .cloned()
        .collect();
    let mut reply_links = Vec::new();
    let excerpt = parent.map(|p| {
        let content = if reply {
            answer_text(&p.content)
        } else {
            &p.content
        };
        crate::app::extract_image_links(content, &mut reply_links)
            .chars()
            .take(600)
            .collect::<String>()
    });
    if text.is_empty()
        && reply_images.is_empty()
        && reply_links.is_empty()
        && msg.attachments.is_empty()
    {
        return None;
    }
    let mentions: Vec<_> = msg.mentions.iter().filter(|u| u.id.get()!=bot).take(20).map(|u|
        json!({"user":format!("<@{}>",u.id),"username":u.name,"nick":u.member.as_ref().and_then(|m| m.nick.as_ref())})
    ).collect();
    let metadata = json!({
        "author": author(&msg.author, msg.member.as_ref().and_then(|m|m.nick.as_deref())),
        "channel": format!("<#{}>",msg.channel_id), "message":message_link(guild,msg), "message_id":msg.id.to_string(),
        "mentions":mentions, "minute":msg.timestamp.as_secs()/60, "guild_id":guild.to_string(),
        "reply_to":parent.map(|p| json!({
            "message":message_link(guild,p), "message_id":p.id.to_string(),
            "author":author(&p.author,p.member.as_ref().and_then(|m| m.nick.as_deref())),
            "excerpt":excerpt
        })),
    });
    Some(Turn {
        text: text.to_owned(),
        passive,
        requires_context: passive || !explicit || text.is_empty(),
        metadata: metadata.to_string(),
        attachments: msg.attachments.clone(),
        message_id: Some(msg.id.get()),
        reply_id: parent.map(|p| p.id.get()),
        reply_images,
        reply_links,
        ..Default::default()
    })
}

// Discord counts UTF-16 code units. Only shorten the displayed text, never
// the conversation record or the metadata line.
pub(super) fn caption(content: Option<String>, note: Option<&String>) -> Option<String> {
    let Some(note) = note else {
        return content;
    };
    let mut text = content.unwrap_or_default();
    let limit = 2000 - 4 - note.encode_utf16().count();
    if text.encode_utf16().count() > limit {
        let mut left = limit - 1;
        text.truncate(
            text.char_indices()
                .find_map(|(i, c)| {
                    if c.len_utf16() > left {
                        return Some(i);
                    }
                    left -= c.len_utf16();
                    None
                })
                .unwrap(),
        );
        text.push('…');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str("-# ");
    text.push_str(note);
    Some(text)
}

#[derive(Default)]
struct Media {
    files: Vec<twilight_model::http::attachment::Attachment>,
    controls: Vec<Component>,
}

async fn send(
    http: &Client,
    channel: Id<ChannelMarker>,
    original: Id<MessageMarker>,
    progress: Option<Id<MessageMarker>>,
    content: Option<&str>,
    embeds: &[Embed],
    media: &Media,
) -> Result<Id<MessageMarker>> {
    let allowed = AllowedMentions::default();
    if let Some(id) = progress {
        let mut update = http
            .update_message(channel, id)
            .allowed_mentions(Some(&allowed))
            .content(content)
            .embeds(Some(embeds));
        if !media.files.is_empty() {
            update = update
                .attachments(&media.files)
                .components(Some(&media.controls));
        }
        match update.await {
            Ok(_) => return Ok(id),
            Err(error) if matches!(error.kind(), twilight_http::error::ErrorType::Response {status,..} if status.get()==404) =>
                {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut send = http
        .create_message(channel)
        .reply(original)
        .allowed_mentions(Some(&allowed));
    if !embeds.is_empty() {
        send = send.embeds(embeds);
    }
    if let Some(content) = content {
        send = send.content(content);
    }
    if !media.files.is_empty() {
        send = send.attachments(&media.files);
        if !media.controls.is_empty() {
            send = send.components(&media.controls);
        }
    }
    Ok(send.await?.model().await?.id)
}

pub(super) fn watchable(message: &Message) -> bool {
    !message.author.bot
        && message.webhook_id.is_none()
        && matches!(message.kind, MessageType::Regular | MessageType::Reply)
        && !message.content.trim().is_empty()
}

pub(super) async fn send_detection(
    http: &Client,
    channel: Id<ChannelMarker>,
    original: Id<MessageMarker>,
    reply: Reply,
) -> Result<Option<String>> {
    let (body, embeds) = match reply {
        Reply::Text(text) => (Some(text), vec![]),
        Reply::Embed { embed, .. } => (None, vec![*embed]),
        _ => anyhow::bail!("検知結果はテキストまたは埋め込みで返してください"),
    };
    send(
        http,
        channel,
        original,
        None,
        body.as_deref(),
        &embeds,
        &Media::default(),
    )
    .await?;
    Ok(body)
}

pub(super) async fn respond(
    app: &App,
    http: &std::sync::Arc<Client>,
    guild: u64,
    message: &Message,
    mut turn: Turn,
) -> Result<()> {
    let channel = message.channel_id;
    if turn.passive {
        app.mention(
            guild,
            channel.get(),
            message.author.id.get(),
            turn,
            std::future::pending(),
        )
        .await?;
        return Ok(());
    }
    let display = turn.display.clone();
    let (sender, mut updates) = mpsc::channel(1);
    turn.progress = Some(sender);
    turn.http = Some(http.clone());
    let mut progress = None;
    let run = app.mention(
        guild,
        channel.get(),
        message.author.id.get(),
        turn,
        super::typing(http, channel),
    );
    let report = async {
        while let Some(text) = updates.recv().await {
            if updates.is_closed() {
                break;
            }
            if let Ok(Ok(id)) = tokio::time::timeout(
                Duration::from_secs(6),
                send(
                    http,
                    channel,
                    message.id,
                    progress,
                    None,
                    &[notice::progress(text)],
                    &Media::default(),
                ),
            )
            .await
            {
                progress = Some(id);
            }
        }
    };
    let (result, ()) = tokio::join!(run, report);
    let mut media = Media::default();
    let (text, embeds) = match result {
        Ok(None) => return Ok(()),
        Ok(Some(Reply::Text(text))) => (caption(Some(text), notice::subtext(&display)), vec![]),
        Ok(Some(Reply::Embed { embed, .. })) => (None, vec![*embed]),
        Ok(Some(Reply::Attachments(mut files))) => {
            let text = caption(files[0].caption.take(), notice::subtext(&display));
            media.controls = expressions::buttons(
                app,
                guild,
                channel.get(),
                message.author.id.get(),
                &mut files,
            );
            media.files = attachments(files);
            (text, vec![])
        }
        Ok(_) => unreachable!(),
        Err(error) => {
            // Guest errors may embed arbitrary message text. Only surface
            // host-authored diagnostics and the runtime's fixed trap code.
            let text = if let Some(public) = error.downcast_ref::<UserError>() {
                eprintln!("Guild {guild} で会話の処理に失敗しました（{public}）");
                public.0.as_str()
            } else if let Some(trap) = error.downcast_ref::<wasmtime::Trap>() {
                eprintln!("Guild {guild} の会話プラグインが停止しました（{trap:?}）");
                "会話プラグインの実行中にエラーが発生しました。"
            } else {
                eprintln!("Guild {guild} で会話の処理に失敗しました（内部エラー）");
                "応答を生成できませんでした。"
            };
            (None, vec![notice::error(text)])
        }
    };
    let sent = send(
        http,
        channel,
        message.id,
        progress,
        text.as_deref(),
        &embeds,
        &media,
    )
    .await?;
    if super::redraw::editable(&media.controls) {
        let http = http.clone();
        tokio::spawn(async move {
            super::redraw::expire(http.update_message(channel, sent).components(Some(&[]))).await;
        });
    }
    // A progress message may have been edited in place. Speak the final body once.
    if let Some(body) = text
        .as_deref()
        .map(answer_text)
        .filter(|s| !s.trim().is_empty())
    {
        app.voice_reply(guild, channel.get(), body);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> Message {
        serde_json::from_value(json!({
            "id":"123","channel_id":"9","guild_id":"1","type":0,
            "author":{"id":"3","username":"hana","global_name":"はな","discriminator":"0"},
            "content":"質問", "timestamp":"2026-01-01T00:00:00.000000+00:00","tts":false,
            "mention_everyone":false,"mentions":[],"mention_roles":[],
            "attachments":[],"embeds":[],"pinned":false
        }))
        .unwrap()
    }

    #[test]
    fn watchers_skip_system_posts_and_bot_or_webhook_loops() {
        let mut m = message();
        assert!(watchable(&m));
        m.kind = MessageType::Reply;
        assert!(watchable(&m));
        m.author.bot = true;
        assert!(!watchable(&m));
        m.author.bot = false;
        m.webhook_id = Some(Id::new(8));
        assert!(!watchable(&m));
        m.webhook_id = None;
        m.kind = MessageType::UserJoin;
        assert!(!watchable(&m));
    }

    #[test]
    fn subtext_on_long_replies_and_files_stays_within_the_discord_limit() {
        let note = "model: test time: 780 ms".to_owned();
        let text = caption(Some("🐈".repeat(1000)), Some(&note)).unwrap();
        assert!(text.encode_utf16().count() <= 2000);
        assert!(text.ends_with(&format!("…\n-# {note}")));
        let file = caption(None, Some(&note)).unwrap();
        assert_eq!(file, format!("-# {note}"));
        assert_eq!(answer_text(&file), "");
        assert_eq!(answer_text("図\n-# モデル test  ·  応答 20 ms"), "図");
        let example = "例\n-# model: test time: 780 ms\n補足";
        assert_eq!(answer_text(example), example);
    }

    #[test]
    fn reply_without_ping_includes_source_and_preserves_other_mentions() {
        let mut msg = message();
        assert!(incoming(1, 42, &msg, false).is_none());
        assert!(incoming(1, 42, &msg, true).unwrap().passive);
        let mut parent = message();
        parent.id = Id::new(99);
        parent.author.id = Id::new(42);
        parent.author.bot = true;
        parent.content = "前の回答\n-# model: test time: 320 ms".into();
        msg.kind = MessageType::Reply;
        msg.referenced_message = Some(Box::new(parent));
        let turn = incoming(1, 42, &msg, false).unwrap();
        assert_eq!(turn.text, "質問");
        assert!(!incoming(1, 42, &msg, true).unwrap().passive);
        assert!(turn.requires_context);
        assert!(
            turn.metadata
                .contains("https://discord.com/channels/1/9/99")
        );
        assert!(!turn.metadata.contains("320 ms"));
        assert!(turn.metadata.contains("はな") && turn.metadata.contains("前の回答"));
        msg.referenced_message.as_mut().unwrap().author.id = Id::new(4);
        assert!(incoming(1, 42, &msg, false).is_none());
        msg.mentions = serde_json::from_value(json!([
            {"id":"42","username":"bot","discriminator":"0","public_flags":0},
            {"id":"5","username":"yuki","discriminator":"0","public_flags":0}
        ]))
        .unwrap();
        msg.content = "<@!42> <@5> について".into();
        let turn = incoming(1, 42, &msg, false).unwrap();
        assert_eq!(turn.text, "<@5> について");
        assert!(!turn.requires_context);
        assert!(turn.metadata.contains("yuki"));
        assert!(turn.metadata.contains("model: test time: 320 ms"));
        msg.content = "<@42>".into();
        let link = "https://images.example/test.png?key=Q%2B";
        msg.referenced_message.as_mut().unwrap().content = link.into();
        let turn = incoming(1, 42, &msg, false).unwrap();
        assert_eq!(turn.reply_links, [link]);
        assert!(!turn.metadata.contains("key="));
        msg.author.bot = true;
        assert!(incoming(1, 42, &msg, false).is_none());
        msg.author.bot = false;
        msg.webhook_id = Some(Id::new(2));
        assert!(incoming(1, 42, &msg, false).is_none());
    }

    #[test]
    fn replies_use_images_from_our_public_interaction_responses_only() {
        let mut parent = message();
        parent.id = Id::new(99);
        parent.kind = MessageType::ChatInputCommand;
        parent.author.id = Id::new(42);
        parent.author.bot = true;
        parent.application_id = Some(Id::new(42));
        parent.webhook_id = Some(Id::new(42));
        parent.attachments = serde_json::from_value(json!([
            {"id":"5","filename":"plot.png","content_type":"image/png","size":45,
             "url":"https://cdn.discordapp.com/attachments/9/5/plot.png","proxy_url":""}
        ]))
        .unwrap();
        let mut msg = message();
        msg.kind = MessageType::Reply;
        msg.referenced_message = Some(Box::new(parent.clone()));
        let turn = incoming(1, 42, &msg, true).unwrap();
        assert!(!turn.passive);
        assert_eq!(turn.reply_id, Some(99));
        assert_eq!(turn.reply_images.len(), 1);

        // Even an explicit mention must not import an ineligible parent's text or files.
        msg.content = "<@42> これを説明して".into();
        msg.mentions = serde_json::from_value(json!([
            {"id":"42","username":"bot","discriminator":"0","public_flags":0}
        ]))
        .unwrap();
        let check = |change: fn(&mut Message)| {
            let mut source = parent.clone();
            change(&mut source);
            let mut reply = msg.clone();
            reply.referenced_message = Some(Box::new(source));
            let turn = incoming(1, 42, &reply, true).unwrap();
            assert!(turn.reply_id.is_none() && turn.reply_images.is_empty());
        };
        check(|p| p.author.id = Id::new(7));
        check(|p| p.webhook_id = Some(Id::new(7)));
        check(|p| p.application_id = None);
        check(|p| p.application_id = Some(Id::new(7)));
        check(|p| p.guild_id = Some(Id::new(2)));
        check(|p| p.channel_id = Id::new(11));
        check(|p| p.flags = Some(MessageFlags::EPHEMERAL));

        parent.attachments[0].ephemeral = true;
        msg.referenced_message = Some(Box::new(parent));
        assert!(incoming(1, 42, &msg, true).unwrap().reply_images.is_empty());
    }

    #[test]
    fn only_directly_addressed_images_start_a_turn() {
        let mut msg = message();
        msg.content = "<@42>".into();
        msg.mentions = serde_json::from_value(json!([
            {"id":"42","username":"bot","discriminator":"0","public_flags":0}
        ]))
        .unwrap();
        assert!(incoming(1, 42, &msg, false).is_none());
        msg.attachments = serde_json::from_value(json!([
            {"id":"5","filename":"x.png","content_type":"image/png","size":45,
             "url":"https://cdn.discordapp.com/attachments/9/5/x.png?secret=123","proxy_url":""}
        ]))
        .unwrap();
        let turn = incoming(1, 42, &msg, false).unwrap();
        assert_eq!(turn.attachments.len(), 1);
        assert!(turn.requires_context);
        assert!(!turn.metadata.contains("secret"));
        let mut parent = message();
        parent.attachments = std::mem::take(&mut msg.attachments);
        msg.kind = MessageType::Reply;
        msg.referenced_message = Some(Box::new(parent));
        let quoted = incoming(1, 42, &msg, false).unwrap();
        assert_eq!(quoted.reply_images.len(), 1);
        assert!(quoted.attachments.is_empty() && !quoted.metadata.contains("secret"));
        msg.referenced_message.as_mut().unwrap().channel_id = Id::new(10);
        assert!(incoming(1, 42, &msg, false).is_none());
        msg.content.clear();
        assert!(incoming(1, 42, &msg, false).is_none());
    }
}
