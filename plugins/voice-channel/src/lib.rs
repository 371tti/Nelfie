use serde::{Deserialize, Serialize};
mod dictionary;
use dictionary::Preferences;

#[nelfie_sdk::plugin]
#[requires(api = "voicevox/speech@1", json = "speakers", file = "synthesize")]
mod commands {
    use super::{
        Preferences, Speaker, Voice, dictionary, dictionary::choices, spoken_text, summary,
    };
    use nelfie_sdk::{CommandResponse, Context};

    fn catalog(ctx: &Context) -> Result<Vec<Speaker>, String> {
        ctx.json("voicevox/speech@1.speakers", &serde_json::json!({}))
    }

    type Choices = Result<Vec<(String, String)>, String>;

    fn names(ctx: &Context, partial: &str, _: &[(String, String)]) -> Choices {
        Ok(catalog(ctx)?
            .into_iter()
            .filter(|s| s.name.contains(partial))
            .take(25)
            .map(|s| (s.name.clone(), s.name))
            .collect())
    }

    fn styles(ctx: &Context, partial: &str, args: &[(String, String)]) -> Choices {
        let Some((_, speaker)) = args.iter().find(|(key, _)| key == "speaker") else {
            return Ok(vec![]);
        };
        Ok(catalog(ctx)?
            .into_iter()
            .filter(|s| s.name == *speaker)
            .flat_map(|s| s.styles)
            .filter(|s| s.name.contains(partial))
            .take(25)
            .map(|s| (s.name.clone(), s.name))
            .collect())
    }

    fn ids(ctx: &Context, partial: &str, _: &[(String, String)]) -> Choices {
        Ok(catalog(ctx)?
            .into_iter()
            .flat_map(|s| {
                s.styles.into_iter().map(move |style| {
                    (
                        format!("{} / {} ({})", s.name, style.name, style.id),
                        style.id.to_string(),
                    )
                })
            })
            .filter(|(_, id)| id.starts_with(partial))
            .take(25)
            .collect())
    }

    /// 話者名で検索し、音声合成に使えるスタイル ID を表示します。
    #[command(
        api = "voice-channel/voice@1.speakers",
        discoverable,
        output = "json",
        uses = "voicevox/speech@1.speakers"
    )]
    fn speakers(
        ctx: &Context,
        #[arg("話者名の一部", autocomplete = names)] name: Option<String>,
    ) -> Result<String, String> {
        let mut list = catalog(ctx)?;
        if let Some(name) = name {
            list.retain(|speaker| speaker.name.contains(&name));
        }
        if list.is_empty() {
            return Ok("該当する話者がいません。".into());
        }
        ctx.notice("Available Voices")?;
        Ok(summary(list))
    }

    /// 単語の読みを登録・変更します。初期設定では自分の辞書に保存します。
    #[command(path = "vc dict set", uses = "user.settings", uses = "storage.channel")]
    fn dict_set(
        ctx: &Context,
        #[arg("単語", min_length=1, max_length=36, autocomplete=choices)] word: String,
        #[arg("読み", min_length = 1, max_length = 48)] reading: String,
        #[arg("チャンネル全員に適用（管理権限が必要）")] shared: Option<bool>,
    ) -> Result<CommandResponse, String> {
        dictionary::edit(ctx, shared.unwrap_or(false), &word, Some(&reading))
    }

    /// 個人またはチャンネルの読み辞書から単語を削除します。
    #[command(
        path = "vc dict delete",
        uses = "user.settings",
        uses = "storage.channel"
    )]
    fn dict_delete(
        ctx: &Context,
        #[arg("削除する単語", min_length=1, max_length=36, autocomplete=choices)] word: String,
        #[arg("チャンネル辞書から削除（管理権限が必要）")] shared: Option<bool>,
    ) -> Result<CommandResponse, String> {
        dictionary::edit(ctx, shared.unwrap_or(false), &word, None)
    }

    /// 個人またはチャンネルの読み辞書を一覧表示します。
    #[command(
        path = "vc dict list",
        uses = "user.settings",
        uses = "storage.channel"
    )]
    fn dict_list(
        ctx: &Context,
        #[arg("チャンネル辞書を表示")] shared: Option<bool>,
        #[arg("表示するページ", min = 1, max = 32)] page: Option<i64>,
    ) -> Result<String, String> {
        ctx.notice("Pronunciation Dictionary")?;
        dictionary::list(ctx, shared.unwrap_or(false), page.unwrap_or(1) as usize)
    }

    /// 指定した話者でテキストを読み上げます。
    #[command(
        uses = "voicevox/speech@1.synthesize",
        uses = "voicevox/speech@1.speakers",
        uses = "user.settings",
        uses = "storage.channel"
    )]
    fn speak(
        ctx: &Context,
        #[arg("読み上げるテキスト", max_length = 200)] text: String,
        #[arg("話者 ID（省略時は個人設定を使用）", autocomplete = ids)] speaker: Option<i64>,
    ) -> Result<CommandResponse, String> {
        if text.trim().is_empty() {
            return Ok(CommandResponse::Text(
                "読み上げるテキストを入力してください。".into(),
            ));
        }
        let prefs = Preferences::read(ctx)?;
        let (mut voice, _) = prefs.voice(ctx)?;
        if let Some(id) = speaker {
            if !catalog(ctx)?
                .iter()
                .flat_map(|s| &s.styles)
                .any(|s| i64::from(s.id) == id)
            {
                return Ok(CommandResponse::Text(
                    "指定した話者 ID が見つかりません。".into(),
                ));
            }
            voice.speaker = id as u32;
        }
        let text = prefs.pronounce(ctx, &text)?;
        voice.synthesize(ctx, &text)
    }

    /// 自分の話者とスタイルを設定します。
    #[command(
        path = "vc speaker",
        uses = "user.settings",
        uses = "voicevox/speech@1.speakers"
    )]
    fn speaker(
        ctx: &Context,
        #[arg("話者名", autocomplete = names)] speaker: String,
        #[arg("スタイル名", autocomplete = styles)] style: String,
        #[arg("話速（省略時は変更なし）", min = 0.5, max = 2.0)] speed: Option<f64>,
        #[arg("音高（省略時は変更なし）", min = -0.15, max = 0.15)] pitch: Option<f64>,
    ) -> Result<CommandResponse, String> {
        let Some(person) = catalog(ctx)?.into_iter().find(|s| s.name == speaker) else {
            return Ok(CommandResponse::Text(
                "話者が見つかりません。候補から選んでください。".into(),
            ));
        };
        let Some(selected) = person.styles.iter().find(|s| s.name == style) else {
            return Ok(CommandResponse::Text(format!(
                "{} のスタイルを候補から選んでください。",
                person.name
            )));
        };
        let mut prefs = Preferences::read(ctx)?;
        let (previous, _) = prefs.voice(ctx)?;
        let voice = Voice {
            speaker: selected.id,
            speed: speed.unwrap_or(previous.speed),
            pitch: pitch.unwrap_or(previous.pitch),
        };
        prefs
            .voices
            .insert(ctx.provider_id("voicevox/speech@1")?, voice);
        prefs.save(
            ctx,
            "Voice Updated",
            format!("{} / {}　{}", speaker, style, voice.description()),
        )
    }

    /// 自分の読み上げ設定を確認します。
    #[command(
        path = "vc status",
        uses = "user.settings",
        uses = "voicevox/speech@1.speakers"
    )]
    fn status(ctx: &Context) -> Result<nelfie_sdk::Embed, String> {
        let (voice, personal) = Preferences::read(ctx)?.voice(ctx)?;
        let speaker = catalog(ctx)?.into_iter().find_map(|person| {
            person
                .styles
                .iter()
                .find(|style| style.id == voice.speaker)
                .map(|style| format!("{} / {}", person.name, style.name))
        });
        let title = if personal {
            "Your Voice Settings"
        } else {
            "Default Voice Settings"
        };
        ctx.notice(title)?;
        Ok(nelfie_sdk::Embed::new(title)
            .description(speaker.unwrap_or_else(|| "この話者は現在利用できません。".into()))
            .field("Speaker ID", voice.speaker.to_string(), true)
            .field("Speed", format!("{:.2} 倍", voice.speed), true)
            .field("Pitch", format!("{:+.2}", voice.pitch), true)
            .field(
                "Bot Replies",
                if ctx.setting("bot_read")? == "true" {
                    "オン"
                } else {
                    "オフ"
                },
                true,
            )
            .field(
                "Announcements",
                if ctx.setting("system_read")? == "true" {
                    "オン"
                } else {
                    "オフ"
                },
                false,
            ))
    }

    /// 自分の読み上げ設定を既定値に戻します。
    #[command(
        path = "vc reset",
        uses = "user.settings",
        uses = "voicevox/speech@1.speakers"
    )]
    fn reset(ctx: &Context) -> Result<CommandResponse, String> {
        let mut prefs = Preferences::read(ctx)?;
        prefs.voices.remove(&ctx.provider_id("voicevox/speech@1")?);
        prefs.save(
            ctx,
            "Voice Settings Reset",
            "個人辞書は保持しています。".into(),
        )
    }

    /// 参加中のボイスチャンネルでこのチャンネルの投稿を読み上げます。
    #[command(
        path = "vc join",
        uses = "discord.voice",
        uses = "discord.messages.read",
        uses = "discord.voice.announcements",
        uses = "storage.channel",
        uses = "user.settings",
        uses = "voicevox/speech@1.synthesize"
    )]
    fn join(ctx: &Context) -> Result<CommandResponse, String> {
        let Some(message) = &ctx.message else {
            return ctx.listen(
                ctx.setting("system_read")? == "true",
                ctx.setting("bot_read")? == "true",
            );
        };
        let text = spoken_text(message);
        if text.is_empty() {
            return Ok(CommandResponse::Ignore);
        }
        let prefs = Preferences::read(ctx)?;
        let (voice, _) = prefs.voice(ctx)?;
        let text = prefs.pronounce(ctx, &text)?;
        voice.synthesize(ctx, &super::truncate(text, 200, 195))
    }

    /// 読み上げを終了し、ボイスチャンネルから退出します。
    #[command(path = "vc leave", uses = "discord.voice")]
    fn leave(_ctx: &Context) -> Result<CommandResponse, String> {
        Ok(CommandResponse::Leave)
    }
}

#[derive(Deserialize, Serialize, Clone, Copy)]
struct Voice {
    speaker: u32,
    speed: f64,
    pitch: f64,
}

impl Preferences {
    fn voice(&self, ctx: &nelfie_sdk::Context) -> Result<(Voice, bool), String> {
        if let Some(&voice) = self.voices.get(&ctx.provider_id("voicevox/speech@1")?) {
            return Ok((voice, true));
        }
        Ok((
            Voice {
                speaker: ctx
                    .setting("speaker")?
                    .parse()
                    .map_err(|_| "既定の話者 ID が不正です")?,
                speed: 1.0,
                pitch: 0.0,
            },
            false,
        ))
    }
}

impl Voice {
    fn description(&self) -> String {
        format!(
            "Speaker ID: {}  ·  Speed: {}  ·  Pitch: {}",
            self.speaker, self.speed, self.pitch
        )
    }

    fn synthesize(
        &self,
        ctx: &nelfie_sdk::Context,
        text: &str,
    ) -> Result<nelfie_sdk::CommandResponse, String> {
        ctx.attachment("voicevox/speech@1.synthesize", &serde_json::json!({"speaker": self.speaker, "text": text, "speed": self.speed, "pitch": self.pitch}))
    }
}

fn spoken_text(message: &str) -> String {
    let markup = regex_lite::Regex::new(r"(?is)```.*?(?:```|$)|`[^`]*`|\|\|.*?\|\||<?https?://[^\s>]+>?|<[@#][!&]?[0-9]+>|<a?:[^:>]+:[0-9]+>|@everyone|@here").unwrap();
    let cleaned = markup.replace_all(message, " ");
    let text = cleaned
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    truncate(text, 100, 100)
}

fn truncate(mut text: String, max: usize, keep: usize) -> String {
    if text.chars().count() > max {
        text.truncate(text.char_indices().nth(keep).unwrap().0);
        text.push_str("、以下省略");
    }
    text
}

#[derive(Deserialize)]
struct Speaker {
    name: String,
    styles: Vec<Style>,
}
#[derive(Deserialize)]
struct Style {
    name: String,
    id: u32,
}

fn summary(list: Vec<Speaker>) -> String {
    let mut text = String::from("Speakers (Style ID)");
    let mut remaining = 2000 - text.encode_utf16().count();
    const MORE: &str = "\n… 以下省略";
    for speaker in list {
        let styles = speaker
            .styles
            .into_iter()
            .map(|s| format!("{} ({})", s.name, s.id))
            .collect::<Vec<_>>()
            .join("、");
        let line = format!("\n{}　{styles}", speaker.name);
        let size = line.encode_utf16().count();
        if size + MORE.encode_utf16().count() > remaining {
            text.push_str(MORE);
            break;
        }
        text.push_str(&line);
        remaining -= size;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_skips_discord_markup_and_truncates_at_character_boundaries() {
        assert_eq!(
            spoken_text(
                "こんにちは<@!123> <#456> https://example.org/a
```rs
hello
```世界"
            ),
            "こんにちは\n世界"
        );
        assert_eq!(spoken_text("||秘密|| `command` <:smile:123>"), "");
        assert_eq!(
            spoken_text(&"声".repeat(101)),
            format!("{}、以下省略", "声".repeat(100))
        );
    }

    #[test]
    fn speaker_summary_preserves_whole_names_and_ids() {
        let list = (0..200)
            .map(|id| Speaker {
                name: "🎵話者".into(),
                styles: vec![Style {
                    id,
                    name: "標準".into(),
                }],
            })
            .collect();
        let summary = summary(list);
        assert!(summary.encode_utf16().count() <= 2000);
        assert!(summary.contains("🎵話者　標準 (0)"));
        assert!(summary.ends_with("以下省略"));
    }
}
