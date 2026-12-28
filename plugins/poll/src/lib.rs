#[nelfie_sdk::plugin]
mod commands {
    use nelfie_community::*;
    use nelfie_sdk::{Context, Embed};
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Serialize, Deserialize)]
    struct Poll {
        round: Round,
        question: String,
        options: Vec<String>,
        votes: BTreeMap<u64, usize>,
    }

    impl Poll {
        fn results(&self) -> Embed {
            let total = self.votes.len();
            let mut counts = vec![0; self.options.len()];
            for &vote in self.votes.values() {
                counts[vote] += 1;
            }
            let best = counts.iter().max().copied().unwrap_or(0);
            let mut card = Embed::new(if self.round.open() {
                "Live Poll Results"
            } else {
                "Poll Results"
            })
            .description(&self.question);
            for (option, count) in self.options.iter().zip(counts) {
                let share = count as f64 / total.max(1) as f64;
                let blocks = (share * 10.).round() as usize;
                let top = if count == best && count > 0 {
                    "　最多"
                } else {
                    ""
                };
                card = card.field(
                    option,
                    format!(
                        "{}{}　**{count} 票**（{:.1}%）{top}",
                        "▰".repeat(blocks),
                        "▱".repeat(10 - blocks),
                        share * 100.
                    ),
                    false,
                );
            }
            card.field("Voters", format!("{total} 人"), true).field(
                "Deadline",
                self.round.timing(),
                true,
            )
        }
    }

    /// 選択肢を「|」や読点で区切って投票を作成します。1 人 1 票です。
    #[command(path = "poll create", uses = "storage.channel", uses = "discord.actor")]
    fn create(
        ctx: &Context,
        #[arg("質問", min_length = 1, max_length = 160)] question: String,
        #[arg(
            "2〜5 件。「和食 | 洋食 | 中華」のように区切ってください",
            min_length = 3,
            max_length = 220
        )]
        choices: String,
        #[arg("締切までの分数（既定 1 日、最大 7 日）", min = 1, max = 10080)] minutes: Option<i64>,
    ) -> Reply {
        if restricted(ctx)? {
            return info(
                "Permission Required",
                "このサーバーではチャンネルの管理権限が必要です。",
            );
        }
        if read::<Poll>(ctx)?.is_some_and(|poll| poll.round.open()) {
            return info(
                "Poll Already Open",
                "結果を確認するか、今の投票を締め切ってから作成してください。",
            );
        }
        let options: Vec<_> = choices
            .split(['|', '｜', '、', ',', '\n'])
            .map(|s| s.trim().to_owned())
            .collect();
        if question.trim().is_empty()
            || !(2..=5).contains(&options.len())
            || options
                .iter()
                .enumerate()
                .any(|(i, v)| v.is_empty() || v.chars().count() > 36 || options[..i].contains(v))
        {
            return info(
                "Invalid Poll",
                "選択肢は 1 件 36 文字まで、重複しない 2〜5 件を指定します。例　和食 | 洋食 | 中華",
            );
        }
        let poll = Poll {
            round: Round::new(ctx, now() + minutes.unwrap_or(1440) as u64 * 60)?,
            question: question.trim().into(),
            options,
            votes: BTreeMap::new(),
        };
        let mut card = Embed::new("Poll Open")
            .description(&poll.question)
            .field("Deadline", poll.round.timing(), false)
            .field(
                "How to Vote",
                "別の選択肢を押すと変更、同じものをもう一度押すと取り消せます。結果は `results` で確認できます。投票者名は表示されません。",
                false,
            );
        for (i, option) in poll.options.iter().enumerate() {
            card = card.button(poll.round.button(option, actions::vote, i));
        }
        save(&poll, card)
    }

    #[button(id = "poll.vote.v1", uses = "storage.channel", uses = "discord.actor")]
    fn vote(ctx: &Context) -> Reply {
        let Some(mut poll) = read::<Poll>(ctx)? else {
            return expired();
        };
        let Some(i) = poll.round.selection(ctx) else {
            return expired();
        };
        let id = actor(ctx)?;
        let title = match poll.votes.get(&id) {
            Some(&old) if old == i => {
                poll.votes.remove(&id);
                "Vote Withdrawn"
            }
            Some(_) => {
                poll.votes.insert(id, i);
                "Vote Changed"
            }
            None if poll.votes.len() >= LIMIT => return full(),
            None => {
                poll.votes.insert(id, i);
                "Vote Recorded"
            }
        };
        save(
            &poll,
            Embed::new(title).description(&poll.question).field(
                "Your Vote",
                poll.votes
                    .get(&id)
                    .map_or("未投票", |&n| poll.options[n].as_str()),
                false,
            ),
        )
    }

    /// このチャンネルの投票の途中経過または最終結果を表示します。
    #[command(path = "poll results", uses = "storage.channel")]
    fn results(ctx: &Context) -> Result<Embed, String> {
        Ok(read::<Poll>(ctx)?.map_or_else(
            || Embed::new("No Poll").description("このチャンネルに投票はありません。"),
            |p| p.results(),
        ))
    }

    /// 作成者または管理者が投票を締め切り、最終結果を表示します。
    #[command(path = "poll close", uses = "storage.channel", uses = "discord.actor")]
    fn close(ctx: &Context) -> Reply {
        let Some(mut poll) = read::<Poll>(ctx)? else {
            return info("No Poll", "投票を作成してから実行してください。");
        };
        if !poll.round.manages(ctx)? {
            return denied();
        }
        poll.round.deadline = poll.round.deadline.min(now());
        save(&poll, poll.results())
    }
}
