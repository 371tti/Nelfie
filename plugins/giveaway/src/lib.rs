#[nelfie_sdk::plugin]
mod commands {
    use nelfie_community::*;
    use nelfie_sdk::{Context, Embed, dispatch::Response, random_u64};
    use serde::{Deserialize, Serialize};

    const DRAW_INFO: &str = "締切後、誰かが `draw` を実行すると当選者が公開されます。応募者が当選枠以下なら全員が当選します。";

    #[derive(Serialize, Deserialize)]
    struct Giveaway {
        round: Round,
        prize: String,
        count: usize,
        entrants: Vec<u64>,
        winners: Option<Vec<u64>>,
    }

    #[derive(Serialize, schemars::JsonSchema)]
    struct Status {
        prize: String,
        open: bool,
        deadline_unix: u64,
        slots: usize,
        entrants: usize,
        winner_ids: Option<Vec<String>>,
    }

    /// このチャンネルの抽選の応募人数、締切、当選枠と発表済みの当選者 ID を返します。抽選は実行せず、募集がなければ null。
    #[provide(
        path = "giveaway/draw@1.status",
        discoverable,
        uses = "storage.channel"
    )]
    fn draw_status(ctx: &Context, _: NoArgs) -> Result<Option<Status>, String> {
        Ok(read::<Giveaway>(ctx)?.map(|event| Status {
            prize: event.prize,
            open: event.round.open(),
            deadline_unix: event.round.deadline,
            slots: event.count,
            entrants: event.entrants.len(),
            winner_ids: event
                .winners
                .map(|ids| ids.iter().map(u64::to_string).collect()),
        }))
    }

    impl Giveaway {
        fn card(&self) -> Embed {
            let mut card = Embed::new(match &self.winners {
                Some(_) => "抽選結果",
                None if self.round.open() => "応募受付中",
                None => "応募受付終了",
            })
            .description(&self.prize)
            .field("当選人数", format!("{} 人", self.count), true)
            .field("応募人数", format!("{} 人", self.entrants.len()), true)
            .field("応募締切", self.round.timing(), false);
            if let Some(winners) = &self.winners {
                let names = if winners.is_empty() {
                    "応募はありませんでした。".into()
                } else {
                    winners
                        .iter()
                        .map(|&id| mention(id))
                        .collect::<Vec<_>>()
                        .join("　")
                };
                card = card.color(0xe2ac43).field("当選者", names, false);
            } else {
                card = card.field("抽選方法", DRAW_INFO, false);
            }
            card
        }

        // Partial Fisher–Yates. Reject the incomplete range before taking a remainder.
        fn draw(&mut self) {
            let mut pool = self.entrants.clone();
            let mut winners = vec![];
            for _ in 0..self.count.min(pool.len()) {
                let size = pool.len() as u64;
                let offset = size.wrapping_neg() % size;
                let mut n = random_u64();
                while n < offset {
                    n = random_u64();
                }
                winners.push(pool.swap_remove((n % size) as usize));
            }
            self.winners = Some(winners);
        }
    }

    fn missing() -> Reply {
        info(
            "抽選はありません",
            "新しい抽選を開始するとここで確認できます。",
        )
    }

    /// プレゼント抽選を開始します。既定ではチャンネルの管理権限が必要です。
    #[command(
        path = "giveaway start",
        uses = "storage.channel",
        uses = "discord.actor"
    )]
    fn start(
        ctx: &Context,
        #[arg("景品や応募条件", min_length = 1, max_length = 400)] prize: String,
        #[arg("応募締切までの分数（最大 30 日）", min = 1, max = 43200)] minutes: i64,
        #[arg("当選人数（既定 1 人）", min = 1, max = 20)] winners: Option<i64>,
    ) -> Reply {
        if restricted(ctx)? {
            return info(
                "管理権限が必要です",
                "このサーバーではチャンネルの管理権限が必要です。",
            );
        }
        if prize.trim().is_empty() {
            return info(
                "景品を入力してください",
                "景品や応募条件を記入してください。",
            );
        }
        if let Some(prev) = read::<Giveaway>(ctx)?
            && prev.winners.is_none()
        {
            return info(
                "前の抽選が残っています",
                if prev.round.open() {
                    "このチャンネルではすでに応募を受け付けています。"
                } else {
                    "draw コマンドで前の抽選結果を確定してください。"
                },
            );
        }
        let event = Giveaway {
            round: Round::new(ctx, now() + minutes as u64 * 60)?,
            prize: prize.trim().into(),
            count: winners.unwrap_or(1) as usize,
            entrants: vec![],
            winners: None,
        };
        let card = Embed::new("プレゼント抽選")
            .description(&event.prize)
            .field("当選人数", format!("{} 人", event.count), true)
            .field("応募締切", event.round.timing(), true)
            .field("抽選方法", DRAW_INFO, false)
            .button(event.round.button("応募する", actions::entry, 0))
            .button(event.round.button("応募を取り消す", actions::entry, 1))
            .button(event.round.button("応募状況", actions::entry, 2));
        save(&event, card)
    }

    #[button(
        id = "giveaway.entry.v1",
        uses = "storage.channel",
        uses = "discord.actor"
    )]
    fn entry(ctx: &Context) -> Reply {
        let Some(mut event) = read::<Giveaway>(ctx)? else {
            return expired();
        };
        let Some(choice) = event.round.selection(ctx) else {
            return expired();
        };
        let user = actor(ctx)?;
        let previous = event.entrants.iter().position(|&id| id == user);
        let title = match (choice, previous) {
            (2, _) => {
                return event
                    .card()
                    .field(
                        "あなたの応募",
                        if previous.is_some() {
                            "応募済み"
                        } else {
                            "未応募"
                        },
                        false,
                    )
                    .into_response();
            }
            (0, Some(_)) => return info("すでに応募しています", "応募は 1 人 1 口です。"),
            (0, None) if event.entrants.len() >= LIMIT => return full(),
            (0, None) => {
                event.entrants.push(user);
                "応募を受け付けました"
            }
            (1, None) => return info("まだ応募していません", "「応募する」から参加できます。"),
            (1, Some(position)) => {
                event.entrants.swap_remove(position);
                "応募を取り消しました"
            }
            _ => return expired(),
        };
        save(
            &event,
            Embed::new(title).description(&event.prize).field(
                "応募締切",
                event.round.timing(),
                false,
            ),
        )
    }

    /// 現在の応募人数と締切、確定済みの当選者を表示します。
    #[command(path = "giveaway status", uses = "storage.channel")]
    fn status(ctx: &Context) -> Reply {
        let Some(event) = read::<Giveaway>(ctx)? else {
            return missing();
        };
        event.card().into_response()
    }

    /// 締切後に当選者を確定します。再実行しても結果は変わりません。
    #[command(path = "giveaway draw", uses = "storage.channel")]
    fn draw(ctx: &Context) -> Reply {
        let Some(mut event) = read::<Giveaway>(ctx)? else {
            return missing();
        };
        if event.winners.is_some() {
            return event.card().into_response();
        }
        if event.round.open() {
            return info(
                "まだ応募を受け付けています",
                format!("{} に締め切ってから抽選できます。", event.round.timing()),
            );
        }
        event.draw();
        save(&event, event.card())
    }

    /// 作成者または管理者が締切前の抽選を中止します。応募記録も削除します。
    #[command(
        path = "giveaway cancel",
        uses = "storage.channel",
        uses = "discord.actor"
    )]
    fn cancel(ctx: &Context) -> Reply {
        let Some(event) = read::<Giveaway>(ctx)? else {
            return missing();
        };
        if !event.round.manages(ctx)? {
            return denied();
        }
        if !event.round.open() {
            return info("応募受付終了", "draw コマンドで当選者を確認してください。");
        }
        Embed::new("抽選を中止しました")
            .description(event.prize)
            .save_channel(String::new())
    }
}
