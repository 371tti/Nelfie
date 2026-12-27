use crate::App;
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

pub(super) fn reply(app: &App, guild: u64, origin: &str, command: &CommandData) -> String {
    let Some(plugins) = app.plugin_states(guild) else {
        return "このサーバーはこの Bot の管理対象外です。".into();
    };
    match command.name.as_str() {
        WEB => {
            format!("[Web UI を開く]({origin}/guilds/{guild})\n管理画面へのログインが必要です。")
        }
        PLUGINS => {
            const SIZE: usize = 20;
            if plugins.is_empty() {
                return "導入済みのプラグインはありません。".into();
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
                return format!("ページは 1〜{pages} の範囲で指定してください。");
            }
            let mut text = format!(
                "**導入済みプラグイン**　{} 件　{page}/{pages}",
                plugins.len()
            );
            for (id, enabled) in plugins.iter().skip((page - 1) * SIZE).take(SIZE) {
                text.push_str(&format!(
                    "\n`{id}`　{}",
                    if *enabled { "有効" } else { "無効" }
                ));
            }
            text
        }
        _ => "このコマンドは現在利用できません。".into(),
    }
}
