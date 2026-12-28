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
            let command = plugin
                .package
                .manifest
                .commands
                .iter()
                .find(|c| &c.name == name && c.uses.iter().any(|id| id == policy::WATCH))
                .context("投稿検知の設定が不正です")?;
            // A quiet channel can still accumulate shared records during the reply cooldown.
            if records.cooling_down(channel) && !command.uses.iter().any(|id| id == policy::CHANNEL)
            {
                continue;
            }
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
        run_in(app, 4, cmd, manager, Values::new()).await
    }
    async fn run_in(
        app: &App,
        channel: u64,
        cmd: &str,
        manager: bool,
        args: Values,
    ) -> Result<Reply> {
        let (_, source) = app
            .discord_commands(7)
            .into_iter()
            .find(|(command, _)| cmd.starts_with(&command.name))
            .unwrap();
        let origin = Origin::Discord {
            source: &source,
            user: 9,
            channel,
            elapsed: 1,
            attachment_limit: 1024,
            can_manage: manager,
        };
        app.run(7, origin, cmd, args).await
    }
    async fn detect(app: &App, text: &str) -> Result<Vec<String>> {
        let mut cards = vec![];
        for watch in app.watchers(7, 4)? {
            match app.watch_reply(watch, 9, text.to_owned()).await? {
                None => {}
                Some(Reply::Text(text)) => cards.push(text),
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
                    grants: policy::required(&app.inspect(&zip)?.manifest),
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
            "トマコ",
            "これは ||しんぶんし||",
            "ほら `寝る前に動画をひとつもう朝だ`",
            "https://example.org/新聞紙",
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
        // Exceeds the old 96 character and 10M fuel limits. Only the embedded verse is public.
        let verse = "そういえば寝る前に動画をひとつもう朝だって言ってた";
        let long = format!("{}！{verse}", "猫".repeat(3974));
        assert_eq!(
            detect(&app, &long).await?,
            [
                "川柳を検知！　五・七・五\n**寝る前に**\n　**動画をひとつ**\n　　**もう朝だ**\n読み　ねるまえに　どうがをひとつ　もうあさだ"
            ]
        );
        // Simultaneous posts during a quiet period must both be recorded.
        let next = || {
            app.watchers(7, 4)
                .unwrap()
                .into_iter()
                .find(|w| w.call.package.manifest.id == "senryu")
                .unwrap()
        };
        let (a, b) = tokio::join!(
            app.watch_reply(next(), 10, "会議中猫が画面に入ってく".into()),
            app.watch_reply(next(), 11, "古池や蛙飛びこむ水の音".into())
        );
        assert!(a?.is_none() && b?.is_none());
        let cards = detect(&app, "しんぶんし").await?;
        assert_eq!(cards.len(), 1);
        assert!(cards[0].contains("しん **ぶ** んし"));
        assert!(
            detect(&app, "ちなみに「竹やぶ焼けた」だよ")
                .await?
                .is_empty()
        );
        assert!(detect(&app, "🍅トマト🍅").await?.is_empty());
        // The quiet period suppresses the reply, but both plugins must still record matches.
        assert!(
            detect(&app, "スポーツジム車で行ってチャリをこぐ")
                .await?
                .is_empty()
        );
        assert!(detect(&app, "これはｼﾝﾌﾞﾝｼだよ").await?.is_empty());
        drop(app);
        let app = open(dir.path())?;
        let Reply::Embed { embed, .. } = run(&app, "kaibun list", false).await? else {
            panic!("expected saved palindromes")
        };
        assert_eq!(
            crate::embed_text(&embed),
            "回文の記録　1 / 1\n<@9>\n「シンブンシ」\n\n<@9>\n「トマト」\n\n<@9>\n「竹やぶ焼けた」\n\n<@9>\n「しんぶんし」"
        );
        let Reply::Embed { embed, .. } =
            run_in(&app, 5, "kaibun list", false, Values::new()).await?
        else {
            panic!("expected empty collection")
        };
        assert!(crate::embed_text(&embed).contains("まだ回文がありません"));
        let Reply::Embed { embed, .. } = run(&app, "senryu list", false).await? else {
            panic!("expected saved verses")
        };
        let history = crate::embed_text(&embed);
        for entry in [
            "<@9>\n「スポーツジム\n車で行って\nチャリをこぐ」",
            "<@9>\n「寝る前に\n動画をひとつ\nもう朝だ」",
            "<@10>\n「会議中\n猫が画面に\n入ってく」",
            "<@11>\n「古池や\n蛙飛びこむ\n水の音」",
        ] {
            assert!(history.contains(entry), "{history}");
        }
        assert_eq!(history.matches("<@").count(), 4);
        let Reply::Embed { embed, .. } =
            run_in(&app, 5, "senryu list", false, Values::new()).await?
        else {
            panic!("expected empty collection")
        };
        assert!(crate::embed_text(&embed).contains("まだ句がありません"));
        let pending = app
            .watchers(7, 4)?
            .into_iter()
            .find(|w| w.call.package.manifest.id == "senryu")
            .unwrap();
        run(&app, "senryu disable", true).await?;
        assert!(app.watch_reply(pending, 9, verse.into()).await.is_err());
        assert!(detect(&app, verse).await?.is_empty());
        app.change(
            7,
            &app.view(7)?.revision,
            "kaibun",
            Change::Settings([("min_letters".into(), "7".into())].into()),
        )?;
        assert!(detect(&app, "しんぶんし").await?.is_empty());
        assert_eq!(detect(&app, "竹やぶ焼けた！").await?.len(), 1);
        app.change(7, &app.view(7)?.revision, "kaibun", Change::Disable)?;
        app.change(7, &app.view(7)?.revision, "kaibun", Change::Enable)?;
        assert!(app.watchers(7, 4)?.is_empty());
        run(&app, "senryu enable", true).await?;
        let tanka = "会議中 猫が画面に 入ってく みんなの顔が 笑顔に変わる";
        assert!(detect(&app, tanka).await?.is_empty());
        app.change(
            7,
            &app.view(7)?.revision,
            "senryu",
            Change::Settings([("detect_tanka".to_owned(), "true".to_owned())].into()),
        )?;
        assert_eq!(
            detect(&app, tanka).await?,
            [
                "短歌を検知！　五・七・五・七・七\n**会議中**\n　**猫が画面に**\n　　**入ってく**\n　　　**みんなの顔が**\n　　　　**笑顔に変わる**\n読み　かいぎちゅう　ねこががめんに　はいってく　みんなのかおが　えがおにかわる"
            ]
        );
        Ok(())
    }
}
