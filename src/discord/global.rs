use super::notice;
use crate::{App, Reply};
use std::sync::Arc;
use twilight_model::{
    application::{
        command::{Command, CommandType},
        interaction::{
            InteractionContextType,
            application_command::{CommandData, CommandOptionValue},
        },
    },
    oauth::ApplicationIntegrationType,
};
use twilight_util::builder::command::{CommandBuilder, IntegerBuilder};
use twilight_util::builder::embed::{EmbedFieldBuilder, EmbedFooterBuilder};

const WEB: &str = "web";
const PLUGINS: &str = "plugins";

pub(crate) fn reserved(name: &str) -> bool {
    matches!(name, WEB | PLUGINS)
}

pub(super) fn definitions() -> Arc<[Command]> {
    let command = |name, description| {
        CommandBuilder::new(name, description, CommandType::ChatInput)
            .contexts([InteractionContextType::Guild])
            .integration_types([ApplicationIntegrationType::GuildInstall])
    };
    let mut commands = [
        command(WEB, "このサーバーの Web 管理画面を開きます。").build(),
        command(
            PLUGINS,
            "このサーバーに導入されたプラグインと有効状態を表示します。",
        )
        .option(IntegerBuilder::new("page", "表示するページ").min_value(1))
        .build(),
    ];
    for cmd in &mut commands {
        super::sync::normalize(cmd);
    }
    commands.into()
}

pub(super) fn reply(app: &App, guild: u64, origin: &str, command: &CommandData) -> Reply {
    let Some(plugins) = app.plugin_states(guild) else {
        return super::failure("このサーバーはこの Bot の管理対象外です。".into());
    };
    match command.name.as_str() {
        WEB => {
            let url = format!("{origin}/guilds/{guild}");
            notice::reply(notice::card("Server Dashboard",format!("[Web UI を開く]({url})\nDiscord でログインすると、プラグインの導入・設定・更新ができます。"))
                .url(url).footer(EmbedFooterBuilder::new("Nelfie  ·  Only visible to you")))
        }
        PLUGINS => {
            const SIZE: usize = 20;
            if plugins.is_empty() {
                return notice::info(
                    "Installed Plugins",
                    "導入済みのプラグインはありません。\n`/web` から管理画面を開けます。",
                );
            }
            let page = command
                .options
                .first()
                .and_then(|o| match o.value {
                    CommandOptionValue::Integer(n) => usize::try_from(n).ok(),
                    _ => None,
                })
                .unwrap_or(1);
            let pages = plugins.len().div_ceil(SIZE);
            if !(1..=pages).contains(&page) {
                return super::failure(format!("ページは 1〜{pages} の範囲で指定してください。"));
            }
            let active = plugins.iter().filter(|(_, on)| *on).count();
            let mut card = notice::card(
                "Installed Plugins",
                format!(
                    "導入済み **{}** 件　・　有効 **{active}** 件",
                    plugins.len()
                ),
            )
            .footer(EmbedFooterBuilder::new(format!(
                "Nelfie  ·  Page {page} / {pages}"
            )));
            let selected = plugins.iter().skip((page - 1) * SIZE).take(SIZE);
            for (state, label) in [(true, "Enabled"), (false, "Disabled")] {
                let list = selected
                    .clone()
                    .filter(|(_, on)| *on == state)
                    .map(|(id, _)| format!("`{id}`"))
                    .collect::<Vec<_>>();
                for group in list.chunks(10) {
                    card = card.field(EmbedFieldBuilder::new(label, group.join("\n")).inline());
                }
            }
            notice::reply(card)
        }
        _ => super::failure("このコマンドは現在利用できません。".into()),
    }
}
