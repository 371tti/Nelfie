// Each new post goes only to the explicitly subscribed command in this channel.
// No backfill, detached background task or access to Discord message history.
use super::{Actor, App, Destination, Input, Invocation, Output, Reply, policy};
use anyhow::{Context, Result};

pub(crate) struct Watch {
    guild: u64,
    channel: u64,
    call: Invocation,
}

impl App {
    pub(crate) fn set_message_content(&self, enabled: bool) {
        self.0
            .message_content
            .set(enabled)
            .expect("single Discord gateway");
    }

    pub(crate) fn watchers(&self, guild: u64, channel: u64) -> Result<Vec<Watch>> {
        let state = self.guild(guild)?;
        let mut watches = Vec::new();
        for plugin in state.plugins.values().filter(|p| p.saved.enabled) {
            let records = &plugin.saved.records;
            let Some(name) = records.watches.get(&channel) else {
                continue;
            };
            if records.cooling_down(channel) {
                continue;
            }
            let command = plugin
                .package
                .manifest
                .commands
                .iter()
                .find(|c| &c.name == name && c.uses.iter().any(|id| id == policy::WATCH))
                .context("投稿検知の設定が不正です")?;
            let mut call = Invocation::new(plugin, command.clone(), String::new());
            call.channel = Some(channel);
            watches.push(Watch {
                guild,
                channel,
                call,
            });
        }
        Ok(watches)
    }

    pub(crate) async fn watch_reply(
        &self,
        watch: Watch,
        author: u64,
        text: String,
    ) -> Result<Option<Reply>> {
        let Watch {
            guild,
            channel,
            mut call,
        } = watch;
        let input = Input {
            message: Some(text),
            ..Default::default()
        };
        let (output, _) = self
            .execute(
                guild,
                &mut call,
                &Actor::Discord(author),
                input,
                Destination::Attachment(0),
            )
            .await?;
        let reply = match output {
            Output::Ignore => return Ok(None),
            Output::Text(text, _) => Reply::Text(text),
            Output::Embed(embed, _) => Reply::Embed {
                embed,
                buttons: vec![],
            },
            _ => anyhow::bail!("検知結果はテキストまたは埋め込みで返してください"),
        };
        // A manager may have stopped the watch, or another match may have won the race.
        let mut state = self.guild(guild)?;
        let Some(plugin) = state
            .plugins
            .get_mut(&call.package.manifest.id)
            .filter(|p| p.revision == call.revision && p.saved.enabled)
        else {
            return Ok(None);
        };
        let records = &mut plugin.saved.records;
        if records.watches.get(&channel) != Some(&call.command.name)
            || records.cooling_down(channel)
        {
            return Ok(None);
        }
        records
            .last_reply
            .insert(channel, std::time::Instant::now());
        Ok(Some(reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{Change, Delivery, Origin, testing::artifact},
        config::Values,
        package,
    };
    use std::path::Path;

    fn open(path: &Path) -> Result<App> {
        let app = App::open(path.into(), &[7, 8], false, Default::default())?;
        app.set_message_content(true);
        Ok(app)
    }
    async fn run(app: &App, cmd: &str, manager: bool) -> Result<Reply> {
        let (_, source) = app
            .discord_commands(7)
            .into_iter()
            .find(|(command, _)| cmd.starts_with(&command.name))
            .unwrap();
        let origin = Origin::Discord {
            source: &source,
            user: 9,
            channel: 4,
            elapsed: 1,
            attachment_limit: 1024,
            can_manage: manager,
        };
        app.run(7, origin, cmd, Values::new()).await
    }
    async fn detect(app: &App, text: &str) -> Result<Vec<String>> {
        let mut cards = vec![];
        for watch in app.watchers(7, 4)? {
            match app.watch_reply(watch, 9, text.to_owned()).await? {
                None => {}
                Some(Reply::Embed { embed, .. }) => cards.push(crate::embed_text(&embed)),
                _ => panic!("unexpected output"),
            }
        }
        Ok(cards)
    }

    #[tokio::test]
    async fn channel_watches_are_opt_in_independent_and_revocable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = open(dir.path())?;
        for id in ["senryu", "kaibun"] {
            let zip = artifact(id)?;
            app.install(
                7,
                &app.view(7)?.revision,
                &zip,
                Delivery::Local {
                    digest: package::digest(&zip),
                    grants: [policy::WATCH.to_owned()].into(),
                },
                Values::new(),
                Values::new(),
            )?;
            app.change(7, &app.view(7)?.revision, id, Change::Enable)?;
        }
        run(&app, "senryu enable", false).await?;
        assert!(app.watchers(7, 4)?.is_empty());
        run(&app, "senryu enable", true).await?;
        run(&app, "kaibun enable", true).await?;
        drop(app);
        let app = open(dir.path())?;
        assert_eq!(app.watchers(7, 4)?.len(), 2);
        assert!(app.watchers(7, 3)?.is_empty() && app.watchers(8, 4)?.is_empty());
        for s in [
            "おはよう",
            "あああああああああああああああああ",
            "トマト",
            "||竹やぶ焼けた||",
            "寝る前に、動画をひとつ、もう朝",
        ] {
            assert!(detect(&app, s).await?.is_empty(), "{s}");
        }
        assert!(
            detect(&app, "きょうはもうね ほんとにねむい ねたいよ")
                .await?
                .is_empty()
        );
        let mut pending = app.watchers(7, 4)?;
        let verse = "寝る前に動画をひとつもう朝だ";
        let cards = detect(&app, verse).await?;
        assert_eq!(cards.len(), 1);
        assert!(cards[0].contains("ねるまえに　どうがをひとつ　もうあさだ"));
        // A concurrent match must check the cooldown again after Wasm finishes.
        let second = pending.pop().unwrap();
        assert_eq!(second.call.package.manifest.id, "senryu");
        assert!(app.watch_reply(second, 9, verse.into()).await?.is_none());
        let cards = detect(&app, "竹やぶ焼けた！").await?;
        assert_eq!(cards.len(), 1);
        assert!(cards[0].contains("たけや **ぶ** やけた"));
        drop(app);
        let app = open(dir.path())?;
        let pending = app.watchers(7, 4)?.pop().unwrap();
        run(&app, "senryu disable", true).await?;
        assert!(app.watch_reply(pending, 9, verse.into()).await.is_err());
        assert!(detect(&app, verse).await?.is_empty());
        app.change(7, &app.view(7)?.revision, "kaibun", Change::Disable)?;
        app.change(7, &app.view(7)?.revision, "kaibun", Change::Enable)?;
        assert!(app.watchers(7, 4)?.is_empty());
        run(&app, "senryu enable", true).await?;
        let cards = detect(&app, "会議中 猫が画面に 入ってく みんなの顔が 笑顔に変わる").await?;
        assert!(
            cards.first().is_some_and(|s| s.contains("一首")),
            "{cards:?}"
        );
        Ok(())
    }
}
