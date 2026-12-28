//! Global commands belong to Core. Guild commands come from enabled plugins.
use crate::{
    App, Reply,
    app::{Actor, Control, DiscordRequest, Origin},
    services::UserError,
};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, sync::Arc, time::Instant};
mod chat;
mod expressions;
pub(crate) mod global;
pub(crate) mod notice;
mod options;
mod redraw;
mod sync;
pub(crate) mod voice;
use options::arguments;
pub use sync::Registration;
pub(crate) use sync::Routes;

use twilight_gateway::{Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt};
use twilight_http::Client;
use twilight_model::{
    application::{
        command::{Command, CommandType},
        interaction::{
            Interaction, InteractionData, InteractionType,
            application_command::{CommandData, CommandDataOption, CommandOptionValue},
            modal::ModalInteractionComponent,
        },
    },
    channel::message::{
        AllowedMentions, Component, Embed, MessageFlags,
        component::{ActionRow, Button, ButtonStyle, Label, TextInput, TextInputStyle},
    },
    http::attachment::Attachment,
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
    id::Id,
};
use twilight_util::builder::command::{CommandBuilder, SubCommandBuilder, SubCommandGroupBuilder};

// Discord registers one command ID per root. Keep leaves separate in the
// manifest so each handler retains its own argument types and permissions.
pub(crate) fn definitions(
    commands: &[crate::Command],
    aliases: &crate::config::Values,
) -> Result<Vec<Command>> {
    let mut roots = BTreeMap::<_, Vec<_>>::new();
    for command in commands {
        roots.entry(command.root()).or_default().push(command);
    }
    ensure!(roots.len() <= 100, "ルートコマンドは100件までです");
    for root in aliases.keys() {
        ensure!(
            roots.contains_key(root.as_str()),
            "存在しないルートコマンドです: {root}"
        );
    }
    let mut result = Vec::new();
    for (root, leaves) in roots {
        let name = aliases.get(root).map_or(root, String::as_str);
        ensure!(
            crate::runtime::valid_id(name) && name.len() <= 32,
            "登録名が不正です: {name}"
        );
        ensure!(
            leaves
                .iter()
                .all(|cmd| cmd.name == root || !cmd.uses.iter().any(|s| s == crate::policy::MENU)),
            "メッセージメニューはルートコマンドにのみ指定できます"
        );
        let builder = if let Some(cmd) = leaves.iter().find(|cmd| cmd.name == root) {
            ensure!(
                leaves.len() == 1,
                "/{root} とそのサブコマンドは同時に登録できません"
            );
            if cmd.uses.iter().any(|s| s == crate::policy::MENU) {
                ensure!(
                    cmd.arguments
                        .iter()
                        .any(|a| a.name == "message_id" && a.kind == "string" && a.required)
                        && cmd
                            .arguments
                            .iter()
                            .all(|a| !a.required || a.name == "message_id")
                        && name.starts_with(|c: char| c.is_ascii_lowercase()),
                    "メッセージメニューには英字で始まる登録名と必須の文字列引数 message_id が必要です"
                );
                let mut label = name.to_owned();
                label[..1].make_ascii_uppercase();
                result.push(CommandBuilder::new(label, "", CommandType::Message).build());
            }
            let mut command = CommandBuilder::new(name, &cmd.description, CommandType::ChatInput);
            for option in arguments(cmd) {
                command = command.option(option);
            }
            command
        } else {
            let mut command =
                CommandBuilder::new(name, format!("{name} のコマンド"), CommandType::ChatInput);
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for cmd in leaves {
                let path = &cmd.name[root.len() + 1..];
                let (group, sub) = path
                    .split_once(' ')
                    .map_or((None, path), |(g, s)| (Some(g), s));
                let mut leaf = SubCommandBuilder::new(sub, &cmd.description);
                for argument in arguments(cmd) {
                    leaf = leaf.option(argument);
                }
                if let Some(group) = group {
                    groups.entry(group).or_default().push(leaf);
                } else {
                    command = command.option(leaf);
                }
            }
            for (group, subcommands) in groups {
                command = command.option(
                    SubCommandGroupBuilder::new(group, format!("{group} の操作"))
                        .subcommands(subcommands),
                );
            }
            command
        };
        let command = builder.build();
        twilight_validate::command::options(&command.options)
            .with_context(|| format!("/{name} のサブコマンド名または項目数が不正です"))?;
        // Twilight 0.18's full command validator still uses the old 4000 character limit.
        ensure!(
            twilight_validate::command::command_characters(&command) <= 8000,
            "/{name} の登録内容が8000文字を超えています"
        );
        let mut command = command;
        sync::normalize(&mut command);
        result.push(command);
    }
    Ok(result)
}

pub(crate) fn resolve(
    routes: &Routes,
    guild: u64,
    command: CommandData,
) -> Option<(String, BTreeMap<String, String>, Option<String>)> {
    let route = routes.registered.get(&command.id.get())?;
    if command.guild_id != Some(Id::new(guild)) || route != &command.name {
        return None;
    }
    if command.kind == CommandType::Message
        && command.options.is_empty()
        && route.starts_with(|c: char| c.is_ascii_uppercase())
    {
        let target = command.target_id?;
        return Some((
            command.name.to_ascii_lowercase(),
            BTreeMap::from([("message_id".into(), target.to_string())]),
            None,
        ));
    }
    if command.kind != CommandType::ChatInput || route.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let mut name = command.name;
    let options = match command.options.as_slice() {
        [
            CommandDataOption {
                name: group,
                value: CommandOptionValue::SubCommandGroup(children),
            },
        ] => {
            let [
                CommandDataOption {
                    name: sub,
                    value: CommandOptionValue::SubCommand(args),
                },
            ] = children.as_slice()
            else {
                return None;
            };
            name = format!("{name} {group} {sub}");
            args
        }
        [
            CommandDataOption {
                name: sub,
                value: CommandOptionValue::SubCommand(args),
            },
        ] => {
            name = format!("{name} {sub}");
            args
        }
        _ => &command.options,
    };
    let mut args = BTreeMap::new();
    let mut focused = None;
    for option in options {
        let value = match &option.value {
            CommandOptionValue::String(s) => s.clone(),
            CommandOptionValue::Focused(s, _) if focused.is_none() => {
                focused = Some(option.name.clone());
                s.clone()
            }
            CommandOptionValue::Number(n) => n.to_string(),
            CommandOptionValue::User(id) => id.to_string(),
            CommandOptionValue::Channel(id) => id.to_string(),
            CommandOptionValue::Role(id) => id.to_string(),
            CommandOptionValue::Mentionable(id) => id.to_string(),
            CommandOptionValue::Attachment(id) => id.to_string(),
            CommandOptionValue::Integer(n) => n.to_string(),
            CommandOptionValue::Boolean(b) => b.to_string(),
            _ => return None,
        };
        if args.insert(option.name.clone(), value).is_some() {
            return None;
        }
    }
    Some((name, args, focused))
}

fn button_row(buttons: Vec<Control>) -> Vec<Component> {
    let components = buttons
        .into_iter()
        .map(|button| {
            Component::Button(Button {
                custom_id: Some(button.custom_id),
                disabled: false,
                emoji: None,
                id: None,
                label: Some(button.label),
                sku_id: None,
                style: ButtonStyle::Primary,
                url: None,
            })
        })
        .collect();
    vec![Component::ActionRow(ActionRow {
        id: None,
        components,
    })]
}

fn modal_fields(components: Vec<ModalInteractionComponent>) -> Result<crate::config::Values> {
    let mut values = BTreeMap::new();
    for component in components {
        let ModalInteractionComponent::Label(label) = component else {
            anyhow::bail!("入力欄が不正です")
        };
        let ModalInteractionComponent::TextInput(input) = *label.component else {
            anyhow::bail!("入力欄が不正です")
        };
        ensure!(
            values.insert(input.custom_id, input.value).is_none(),
            "入力欄が重複しています"
        );
    }
    Ok(values)
}

fn failure(text: String) -> Reply {
    Reply::Embed {
        embed: Box::new(notice::error(text)),
        buttons: vec![],
    }
}

fn command_message(reply: Reply, title: &str) -> (Embed, Vec<Component>) {
    let (embed, buttons) = match reply {
        Reply::Embed { embed, buttons } => (*embed, buttons),
        Reply::Buttons { content, buttons } => (notice::card(title, content).build(), buttons),
        Reply::Text(text) => (notice::card(title, text).build(), vec![]),
        _ => unreachable!("attachments and forms are delivered separately"),
    };
    (
        embed,
        if buttons.is_empty() {
            vec![]
        } else {
            button_row(buttons)
        },
    )
}

#[expect(
    deprecated,
    reason = "Twilight requires TextInput.label to be explicitly set to None inside a Label"
)]
fn interaction_response(reply: Reply) -> InteractionResponse {
    let mut data = InteractionResponseData::default();
    let kind = match reply {
        Reply::Form {
            custom_id,
            title,
            fields,
        } => {
            data.custom_id = Some(custom_id);
            data.title = Some(title);
            data.components = Some(
                fields
                    .into_iter()
                    .map(|field| {
                        Component::Label(Label {
                            label: field.description,
                            description: None,
                            id: None,
                            component: Box::new(Component::TextInput(TextInput {
                                custom_id: field.name,
                                id: None,
                                label: None,
                                max_length: Some(4000),
                                min_length: field.required.then_some(1),
                                placeholder: None,
                                required: Some(field.required),
                                style: TextInputStyle::Short,
                                value: None,
                            })),
                        })
                    })
                    .collect(),
            );
            InteractionResponseType::Modal
        }
        reply => {
            data.flags = Some(MessageFlags::EPHEMERAL);
            data.allowed_mentions = Some(AllowedMentions::default());
            let (embed, components) = command_message(reply, "Action Result");
            data.embeds = Some(vec![embed]);
            if !components.is_empty() {
                data.components = Some(components);
            }
            InteractionResponseType::ChannelMessageWithSource
        }
    };
    InteractionResponse {
        kind,
        data: Some(data),
    }
}

async fn respond(
    app: App,
    http: Arc<Client>,
    interaction: Interaction,
    test_mode: bool,
    web_origin: &str,
) -> Result<()> {
    let (Some(guild), Some(user)) = (interaction.guild_id, interaction.author_id()) else {
        return Ok(());
    };
    let (guild, user) = (guild.get(), user.get());
    if let Some(InteractionData::MessageComponent(data)) = &interaction.data
        && data.custom_id.starts_with("e:")
    {
        return redraw::respond(
            &app,
            &http,
            &interaction,
            guild,
            user,
            &data.custom_id,
            data.values.first().map(String::as_str),
        )
        .await;
    }
    if let Some(InteractionData::MessageComponent(data)) = &interaction.data
        && data.custom_id.starts_with("expr:")
    {
        return expressions::confirm(&app, &http, &interaction, guild, user, &data.custom_id).await;
    }
    use twilight_util::snowflake::Snowflake;
    let client = http.interaction(interaction.application_id);
    let author = interaction.author().map(|user| {
        chat::author(
            user,
            interaction.member.as_ref().and_then(|m| m.nick.as_deref()),
        )
    });
    let command = match interaction.data {
        Some(InteractionData::ApplicationCommand(command)) => command,
        Some(data) => {
            let (custom_id, fields) = match data {
                InteractionData::MessageComponent(data) if data.custom_id.starts_with("nf:") => {
                    (data.custom_id, None)
                }
                InteractionData::ModalSubmit(data) if data.custom_id.starts_with("nf:") => {
                    (data.custom_id, Some(modal_fields(data.components)?))
                }
                _ => return Ok(()),
            };
            let reply = match app
                .interact(guild, Actor::Discord(user), &custom_id, fields)
                .await
            {
                Ok(reply) => reply,
                Err(ref error) if let Some(reason) = error.downcast_ref::<UserError>() => {
                    failure(reason.to_string())
                }
                Err(error) => failure(
                    match error.downcast_ref::<crate::app::InteractionDenied>() {
                        Some(reason) => reason.to_string(),
                        None => {
                            eprintln!("Guild {guild} でボタンまたはフォームの実行に失敗しました");
                            "操作を実行できませんでした。コマンドを再実行してください。".into()
                        }
                    },
                ),
            };
            // Opening a modal must be the initial response to the button.
            client
                .create_response(
                    interaction.id,
                    &interaction.token,
                    &interaction_response(reply),
                )
                .await?;
            return Ok(());
        }
        None => return Ok(()),
    };
    if command.guild_id.is_none() && interaction.kind == InteractionType::ApplicationCommand {
        let reply = global::reply(&app, guild, web_origin, &command);
        client
            .create_response(
                interaction.id,
                &interaction.token,
                &interaction_response(reply),
            )
            .await?;
        return Ok(());
    }
    use twilight_model::guild::Permissions;
    let can_manage = interaction
        .member
        .as_ref()
        .and_then(|m| m.permissions)
        .is_some_and(|p| {
            p.intersects(
                Permissions::MANAGE_CHANNELS
                    | Permissions::MANAGE_GUILD
                    | Permissions::ADMINISTRATOR,
            )
        });
    let users: Vec<_> = command
        .resolved
        .iter()
        .flat_map(|data| {
            data.users
                .values()
                .map(|u| chat::author(u, data.members.get(&u.id).and_then(|m| m.nick.as_deref())))
        })
        .collect();
    let uploads = command
        .resolved
        .as_ref()
        .map(|r| r.attachments.values().cloned().collect())
        .unwrap_or_default();
    let resolved = app.discord_request(guild, *command);
    if test_mode && resolved.is_none() {
        return Ok(());
    }
    let channel = interaction
        .channel
        .as_ref()
        .context("チャンネルがありません")?
        .id
        .get();
    if interaction.kind == InteractionType::ApplicationCommandAutocomplete {
        let choices = if let Some(DiscordRequest {
            source,
            name,
            args,
            focused: Some(focused),
            ..
        }) = resolved
        {
            let origin = Origin::Discord {
                can_manage,
                user,
                channel,
                source: &source,
                elapsed: 0,
                attachment_limit: 0,
            };
            match app.complete(guild, origin, &name, args, focused).await {
                Ok((kind, values)) => values
                    .into_iter()
                    .map(|(k, v)| options::choice(&kind, k, v))
                    .collect::<Result<Vec<_>>>()?,
                Err(_) => {
                    eprintln!("Guild {guild} で /{name} の補完に失敗しました");
                    vec![]
                }
            }
        } else {
            vec![]
        };
        client
            .create_response(
                interaction.id,
                &interaction.token,
                &InteractionResponse {
                    kind: InteractionResponseType::ApplicationCommandAutocompleteResult,
                    data: Some(InteractionResponseData {
                        choices: Some(choices),
                        ..Default::default()
                    }),
                },
            )
            .await?;
        return Ok(());
    }
    let private = test_mode || resolved.as_ref().is_some_and(|r| r.private);
    let title = resolved
        .as_ref()
        .map(|r| format!("/{}", r.name))
        .unwrap_or_default();
    let start = Instant::now();
    client
        .create_response(
            interaction.id,
            &interaction.token,
            &InteractionResponse {
                kind: InteractionResponseType::DeferredChannelMessageWithSource,
                data: private.then(|| InteractionResponseData {
                    flags: Some(MessageFlags::EPHEMERAL),
                    ..Default::default()
                }),
            },
        )
        .await?;
    let elapsed = start.elapsed().as_millis() as u64;
    let display = crate::runtime::DisplayHint::default();
    let reply = if let Some(DiscordRequest {
        source,
        name,
        args,
        focused: None,
        ..
    }) = resolved
    {
        let (sender, mut updates) = tokio::sync::mpsc::channel(1);
        let turn = crate::app::Turn {
            metadata: serde_json::json!({"author":author,"mentions":users,"channel":format!("<#{channel}>"), "guild_id":guild.to_string(), "interaction_id":interaction.id.to_string(), "minute":interaction.id.timestamp()/60_000}).to_string(),
            attachments: uploads,
            http: Some(http.clone()),
            progress: Some(sender),
            display: display.clone(),
            ..Default::default()
        };
        let run = app.run_turn(
            guild,
            Origin::Discord {
                can_manage,
                user,
                channel,
                source: &source,
                elapsed,
                attachment_limit: interaction.attachment_size_limit,
            },
            &name,
            args,
            Some(turn),
        );
        let report = async {
            let allowed = AllowedMentions::default();
            while let Some(text) = updates.recv().await {
                if updates.is_closed() {
                    break;
                }
                let embeds = [notice::progress(text)];
                let update = client
                    .update_response(&interaction.token)
                    .allowed_mentions(Some(&allowed))
                    .embeds(Some(&embeds));
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(6), async { update.await })
                        .await;
            }
        };
        let (result, ()) = tokio::join!(run, report);
        match result {
            Ok(reply) => reply,
            Err(error) => {
                eprintln!("Guild {guild} でコマンドの実行に失敗しました");
                failure(match error.downcast_ref::<UserError>() {
                    Some(limit) => limit.to_string(),
                    None => "コマンドを実行できませんでした。".into(),
                })
            }
        }
    } else {
        failure("コマンドが変更されたか、利用できません。".into())
    };
    let mentions = AllowedMentions::default();
    let update = client
        .update_response(&interaction.token)
        .allowed_mentions(Some(&mentions));
    let heading = notice::heading(&reply, &display);
    let body = notice::spoken_reply(&reply, private, heading).map(str::to_owned);
    let subtext = notice::subtext(&display);
    let sent = match reply {
        Reply::Text(text) if subtext.is_some() => {
            let content = chat::caption(Some(text), subtext);
            update.content(content.as_deref()).embeds(Some(&[])).await
        }
        Reply::Form { .. } => unreachable!("only a button can open a modal"),
        Reply::Attachments(mut files) => {
            let caption = chat::caption(files[0].caption.take(), subtext);
            let components = expressions::buttons(&app, guild, channel, user, &mut files);
            let sent = update
                .content(caption.as_deref())
                .embeds(Some(&[]))
                .components(Some(&components))
                .attachments(&attachments(files))
                .await;
            if sent.is_ok() && redraw::editable(&components) {
                let http = http.clone();
                let token = interaction.token.clone();
                tokio::spawn(async move {
                    redraw::expire(
                        http.interaction(interaction.application_id)
                            .update_response(&token)
                            .components(Some(&[])),
                    )
                    .await;
                });
            }
            sent
        }
        reply => {
            let (embed, components) = command_message(reply, heading.unwrap_or(&title));
            update
                .embeds(Some(&[embed]))
                .components(Some(&components))
                .await
        }
    };
    if sent.is_err() {
        eprintln!("Guild {guild} への応答を送信できませんでした");
        if client
            .update_response(&interaction.token)
            .embeds(Some(&[notice::error("応答の送信に失敗しました。")]))
            .await
            .is_err()
        {
            client.delete_response(&interaction.token).await?;
        }
    } else if !private && let Some(text) = heading {
        app.voice_notice(guild, channel, user, text.to_owned());
    } else if let Some(body) = body {
        app.voice_reply(guild, channel, &body);
    }
    Ok(())
}

fn attachments(files: Vec<crate::services::Attachment>) -> Vec<Attachment> {
    files
        .into_iter()
        .enumerate()
        .map(|(id, f)| Attachment::from_bytes(f.filename, f.bytes, id as u64))
        .collect()
}

async fn typing(http: &Client, channel: Id<twilight_model::id::marker::ChannelMarker>) {
    use tokio::time::{Duration, sleep};
    sleep(Duration::from_millis(500)).await;
    loop {
        if http.create_typing_trigger(channel).await.is_err() {
            eprintln!("入力中の表示を更新できませんでした");
            return;
        }
        sleep(Duration::from_secs(8)).await;
    }
}

pub async fn run(
    app: App,
    token: String,
    http: Arc<Client>,
    test_mode: bool,
    enable_voice: bool,
    web_origin: String,
) -> Result<()> {
    let info = http.current_user_application().await?.model().await?;
    ensure!(
        info.interactions_endpoint_url
            .as_deref()
            .is_none_or(str::is_empty),
        "Discord アプリの Interaction は Webhook に設定されています"
    );
    let id = info.id;
    let bot = info.bot.context("Bot 情報がありません")?.id;
    let mut intents = Intents::GUILD_MESSAGES;
    let mut events =
        EventTypeFlags::INTERACTION_CREATE | EventTypeFlags::READY | EventTypeFlags::MESSAGE_CREATE;
    if app.discovers_guilds() || enable_voice {
        intents |= Intents::GUILDS;
        events |= EventTypeFlags::GUILD_CREATE
            | EventTypeFlags::GUILD_DELETE
            | EventTypeFlags::GUILD_UPDATE;
    }
    use twilight_model::oauth::ApplicationFlags;
    let content = info.flags.is_some_and(|flags| {
        flags.intersects(
            ApplicationFlags::GATEWAY_MESSAGE_CONTENT
                | ApplicationFlags::GATEWAY_MESSAGE_CONTENT_LIMITED,
        )
    });
    app.set_message_content(content);
    if content {
        // Discord can omit both text and attachments on replies with notifications off.
        intents |= Intents::MESSAGE_CONTENT;
    }
    if enable_voice {
        ensure!(
            content,
            "Developer Portal で Message Content Intent を有効にしてください"
        );
        intents |= Intents::GUILD_VOICE_STATES;
        events |= EventTypeFlags::VOICE_SERVER_UPDATE | EventTypeFlags::VOICE_STATE_UPDATE;
    }
    let mut shard = Shard::new(ShardId::ONE, token, intents);
    if enable_voice {
        app.enable_voice(voice::Voice::new(shard.sender(), bot.get()));
    }
    let (stop, shutdown) = tokio::sync::watch::channel(());
    let mut workers = tokio::task::JoinSet::new();
    let writer = |guild| {
        sync::worker(
            app.clone(),
            http.clone(),
            id,
            guild,
            test_mode,
            shutdown.clone(),
        )
    };
    for guild in std::iter::once(None).chain(app.guilds().into_iter().map(Some)) {
        workers.spawn(writer(guild));
    }
    let gateway = async {
        use twilight_model::gateway::payload::incoming::GuildCreate;
        loop {
            let event = tokio::select! {
                Some(result) = workers.join_next() => {
                    result??;
                    continue;
                }
                event = shard.next_event(events) => match event {
                    Some(event) => event,
                    None => break,
                },
            };
            if let Ok(event) = &event {
                // A create also carries the initial voice states. Register it first.
                if let Event::GuildCreate(g) = event
                    && let GuildCreate::Available(g) = g.as_ref()
                    && app.joined(g.id.get(), g.name.clone(), g.icon.map(|v| v.to_string()))?
                {
                    workers.spawn(writer(Some(g.id.get())));
                }
                app.voice_event(event);
            }
            match event {
                Ok(Event::GuildDelete(g)) if g.unavailable != Some(true) => app.left(g.id.get()),
                Ok(Event::GuildUpdate(g)) if app.manages(g.id.get()) => {
                    app.joined(g.id.get(), g.name.clone(), g.icon.map(|v| v.to_string()))?;
                }
                Ok(Event::MessageCreate(message)) => {
                    let Some(guild) = message.guild_id.map(|id| id.get()) else {
                        continue;
                    };
                    if !app.manages(guild) {
                        continue;
                    }
                    if content && chat::watchable(&message) {
                        let channel = message.channel_id;
                        let original = message.id;
                        let author = message.author.id.get();
                        for watch in app.watchers(guild, channel.get())? {
                            let (app, http, text) =
                                (app.clone(), http.clone(), message.content.clone());
                            tokio::spawn(async move {
                                match app.watch_reply(watch, author, text).await {
                                    Ok(Some(reply)) => {
                                        match chat::send_detection(&http, channel, original, reply)
                                            .await
                                        {
                                            Ok(Some(text)) => {
                                                app.voice_reply(guild, channel.get(), &text)
                                            }
                                            Ok(None) => (),
                                            Err(_) => eprintln!(
                                                "Guild {guild} で検知結果を送信できませんでした"
                                            ),
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(_) => eprintln!("Guild {guild} の投稿検知に失敗しました"),
                                }
                            });
                        }
                    }
                    let collect =
                        content && app.collects_history(guild, message.channel_id.get())?;
                    let Some(turn) = chat::incoming(guild, bot.get(), &message, collect) else {
                        continue;
                    };
                    let (app, http) = (app.clone(), http.clone());
                    tokio::spawn(async move {
                        if chat::respond(&app, &http, guild, &message, turn)
                            .await
                            .is_err()
                        {
                            eprintln!("Guild {guild} で返信を送信できませんでした");
                        }
                    });
                }
                Ok(Event::Ready(ready)) => {
                    if app.discovers_guilds() {
                        let current: std::collections::HashSet<_> =
                            ready.guilds.iter().map(|g| g.id.get()).collect();
                        for id in app.guilds() {
                            if !current.contains(&id) {
                                app.left(id);
                            }
                        }
                    }
                    eprintln!(
                        "Discord Gateway に接続しました ({} Guild)",
                        ready.guilds.len()
                    );
                }
                Ok(Event::InteractionCreate(event))
                    if matches!(
                        event.kind,
                        InteractionType::ApplicationCommand
                            | InteractionType::ApplicationCommandAutocomplete
                            | InteractionType::MessageComponent
                            | InteractionType::ModalSubmit
                    ) && event.application_id == id =>
                {
                    let (app, http) = (app.clone(), http.clone());
                    let web_origin = web_origin.clone();
                    tokio::spawn(async move {
                        // HTTP error chains may contain an interaction token.
                        if respond(app, http, event.0, test_mode, &web_origin)
                            .await
                            .is_err()
                        {
                            eprintln!("Discord への応答に失敗しました");
                        }
                    });
                }
                Err(error) => eprintln!("Discord Gateway: {error}"),
                _ => {}
            }
        }
        anyhow::bail!("Discord Gateway が終了しました")
    };
    let mut outcome = tokio::select! {
        result = gateway => result,
        signal = tokio::signal::ctrl_c() => signal.map_err(Into::into),
    };
    // Finish in-flight writes before removing test commands.
    drop(stop);
    while let Some(result) = workers.join_next().await {
        if let Err(error) = result.map_err(anyhow::Error::from).and_then(|r| r) {
            if outcome.is_ok() {
                outcome = Err(error);
            } else {
                eprintln!("Discord コマンド同期の終了に失敗しました。{error}");
            }
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    #[test]
    fn menu_binds_the_target_to_its_registered_alias() -> anyhow::Result<()> {
        let mut routes = super::Routes::default();
        routes.registered.insert(20, "Cite".into());
        let data =
            serde_json::json!({"id":"20","guild_id":"42","name":"Cite","type":3,"target_id":"77"});
        let (name, args, focused) =
            super::resolve(&routes, 42, serde_json::from_value(data.clone())?).unwrap();
        assert_eq!(name, "cite");
        assert_eq!(args["message_id"], "77");
        assert!(focused.is_none());
        assert!(super::resolve(&routes, 43, serde_json::from_value(data)?).is_none());
        Ok(())
    }

    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn private_command_responses_keep_controls_and_suppress_mentions() {
        let data = interaction_response(Reply::Buttons {
            content: "<@42>".into(),
            buttons: vec![Control {
                choices: Vec::new(),
                label: "次へ".into(),
                custom_id: "nf:1".into(),
            }],
        })
        .data
        .unwrap();
        assert_eq!(data.flags, Some(MessageFlags::EPHEMERAL));
        assert_eq!(data.allowed_mentions, Some(AllowedMentions::default()));
        assert!(data.content.is_none());
        assert_eq!(data.components.unwrap().len(), 1);
        let embed = data.embeds.unwrap().remove(0);
        assert_eq!(embed.description.as_deref(), Some("<@42>"));
        assert_ne!(
            embed.color,
            command_message(failure("失敗".into()), "Action Result")
                .0
                .color
        );
    }

    #[test]
    fn modal_is_an_initial_response_and_only_accepts_labeled_text_once() -> Result<()> {
        let modal = interaction_response(Reply::Form {
            custom_id: "nf:quiz:submit".into(),
            title: "Quiz Answer".into(),
            fields: vec![crate::Argument {
                name: "answer".into(),
                description: "回答".into(),
                required: true,
                kind: "string".into(),
                ..Default::default()
            }],
        });
        let wire = serde_json::to_value(modal)?;
        assert_eq!(wire["type"], 9);
        let label = &wire["data"]["components"][0];
        assert_eq!(label["type"], 18);
        assert_eq!(label["label"], "回答");
        assert_eq!(label["component"]["type"], 4);
        assert_eq!(label["component"]["custom_id"], "answer");
        assert!(label["component"].get("label").is_none());
        let input: ModalInteractionComponent = serde_json::from_value(json!({
            "type":18, "id":1, "component":{"type":4,"custom_id":"answer","id":2,"value":"東京"}
        }))?;
        assert_eq!(modal_fields(vec![input.clone()])?["answer"], "東京");
        assert!(modal_fields(vec![input.clone(), input]).is_err());
        Ok(())
    }

    #[test]
    fn guild_routes_pin_identity_and_preserve_typed_inputs() {
        let routes = Routes {
            registered: HashMap::from([(42, "demo".to_owned())]),
        };
        let mut data = json!({
            "guild_id":"10","id":"42","name":"demo","type":1,
            "options":[
                {"name":"text","type":3,"value":"001"},
                {"name":"count","type":4,"value":-2},
                {"name":"enabled","type":5,"value":false}
            ]
        });
        let parse = |data: &serde_json::Value| serde_json::from_value(data.clone()).unwrap();
        let (name, args, _) = resolve(&routes, 10, parse(&data)).unwrap();
        assert_eq!(name, "demo");
        assert_eq!(args["text"], "001");
        assert_eq!(args["count"], "-2");
        assert_eq!(args["enabled"], "false");
        assert!(resolve(&routes, 11, parse(&data)).is_none());
        for (key, value) in [("id", "43"), ("name", "renamed"), ("guild_id", "11")] {
            let mut stale = data.clone();
            stale[key] = json!(value);
            assert!(resolve(&routes, 10, parse(&stale)).is_none());
        }
        data["options"] = json!([{"name":"list","type":1}]);
        assert_eq!(resolve(&routes, 10, parse(&data)).unwrap().0, "demo list");
        data["options"] = json!([{"name":"play","type":2,"options":[
            {"name":"answer","type":1,"options":[{"name":"number","type":4,"value":2}]}
        ]}]);
        let (path, args, _) = resolve(&routes, 10, parse(&data)).unwrap();
        assert_eq!(path, "demo play answer");
        assert_eq!(args["number"], "2");
        data["options"] = json!([{"name":"play","type":2,"options":[]}]);
        assert!(resolve(&routes, 10, parse(&data)).is_none());
        data["options"] = json!([{"name":"user","type":6,"value":"123"}]);
        assert_eq!(resolve(&routes, 10, parse(&data)).unwrap().1["user"], "123");
        data["options"] = json!([{"name":"speaker","type":1,"options":[
            {"name":"name","type":3,"value":"ずんだもん"},
            {"name":"style","type":3,"value":"あま","focused":true}
        ]}]);
        let (name, args, focus) = resolve(&routes, 10, parse(&data)).unwrap();
        assert_eq!(name, "demo speaker");
        assert_eq!(focus.as_deref(), Some("style"));
        assert_eq!(args["name"], "ずんだもん");
        assert_eq!(args["style"], "あま");
    }
}
