#[nelfie_sdk::plugin]
mod commands {
    use chrono::NaiveDateTime;
    use nelfie_community::*;
    use nelfie_sdk::{Context, Embed, dispatch::Response};
    use serde::{Deserialize, Serialize};

    const LABELS: [&str; 4] = ["参加", "未定", "欠席", "回答を取り消す"];
    const PAGE: usize = 20;

    #[derive(Serialize, Deserialize)]
    struct Event {
        round: Round,
        title: String,
        start: u64,
        capacity: usize,
        going: Vec<u64>,
        maybe: Vec<u64>,
        absent: Vec<u64>,
    }

    impl Event {
        fn seats(&self) -> (&[u64], &[u64]) {
            self.going.split_at(self.capacity.min(self.going.len()))
        }

        fn groups(&self) -> [(&str, &[u64]); 4] {
            let (going, waiting) = self.seats();
            [
                ("参加", going),
                ("キャンセル待ち", waiting),
                ("未定", &self.maybe),
                ("欠席", &self.absent),
            ]
        }
        fn card(&self) -> Embed {
            let (going, waiting) = self.seats();
            let card = Embed::new(if self.round.open() {
                "RSVPs Open"
            } else {
                "RSVPs Closed"
            })
            .description(&self.title)
            .field(
                "Start Time",
                format!("<t:{0}:F>（<t:{0}:R>）", self.start),
                false,
            );
            let card = if self.capacity < LIMIT {
                card.field(
                    "Going",
                    format!("{} / {} 人", going.len(), self.capacity),
                    true,
                )
                .field("Waitlist", format!("{} 人", waiting.len()), true)
            } else {
                card.field("Going", format!("{} 人", going.len()), true)
            };
            card.field("Maybe", format!("{} 人", self.maybe.len()), true)
                .field("Not Going", format!("{} 人", self.absent.len()), true)
        }

        fn respond(&mut self, user: u64, choice: usize) -> String {
            let prior = [&self.going, &self.maybe, &self.absent]
                .iter()
                .position(|g| g.contains(&user));
            if prior != Some(choice) {
                for group in [&mut self.going, &mut self.maybe, &mut self.absent] {
                    group.retain(|&id| id != user)
                }
                match choice {
                    0 => self.going.push(user),
                    1 => self.maybe.push(user),
                    2 => self.absent.push(user),
                    _ => {
                        return if prior.is_some() {
                            "回答を取り消しました"
                        } else {
                            "まだ回答していません"
                        }
                        .into();
                    }
                }
            }
            if choice == 0
                && let Some(pos) = self.going.iter().position(|&id| id == user)
                && pos >= self.capacity
            {
                return format!("キャンセル待ち {} 番目です", pos - self.capacity + 1);
            }
            format!("「{}」で受け付けています", LABELS[choice])
        }
    }

    fn missing() -> Reply {
        info("No Event", "開催日時を指定して出欠確認を作成してください。")
    }

    /// 開催日時を指定して出欠を取ります。定員を超えたら先着順でキャンセル待ちになります。
    #[command(
        path = "attendance create",
        uses = "storage.channel",
        uses = "discord.actor"
    )]
    fn create(
        ctx: &Context,
        #[arg("イベント名", min_length = 1, max_length = 120)] title: String,
        #[arg(
            "開催日時（例 2027-05-01 19:30、既定は日本時間）",
            min_length = 16,
            max_length = 16
        )]
        start: String,
        #[arg("参加定員（省略すると最大 1000 人）", min = 1, max = 1000)] capacity: Option<i64>,
    ) -> Reply {
        if restricted(ctx)? {
            return info(
                "Permission Required",
                "このサーバーではチャンネルの管理権限が必要です。",
            );
        }
        if title.trim().is_empty() {
            return info(
                "Event Name Required",
                "開催するイベントの名前を指定してください。",
            );
        }
        let Ok(date) = NaiveDateTime::parse_from_str(&start, "%Y-%m-%d %H:%M") else {
            return info(
                "Invalid Start Time",
                "実在する日付と時刻を YYYY-MM-DD HH:MM の形式で指定してください。",
            );
        };
        let offset = ctx
            .setting("utc_offset_minutes")?
            .parse::<i64>()
            .map_err(|e| e.to_string())?;
        let timestamp = date.and_utc().timestamp() - offset * 60;
        let now = now();
        if timestamp <= now as i64 || timestamp > now as i64 + 366 * 86400 {
            return info(
                "Invalid Start Time",
                "現在より後、366 日以内の日時を指定してください。",
            );
        }
        if read::<Event>(ctx)?.is_some_and(|e| e.round.open()) {
            return info(
                "RSVPs Already Open",
                "新しいイベントを作成する前に、前の受付を終了してください。",
            );
        }
        let start = timestamp as u64;
        let event = Event {
            round: Round::new(ctx, start)?,
            title: title.trim().into(),
            start,
            capacity: capacity.unwrap_or(LIMIT as i64) as usize,
            going: vec![],
            maybe: vec![],
            absent: vec![],
        };
        let mut card = Embed::new("Event RSVP")
            .description(&event.title)
            .field("Start Time", format!("<t:{start}:F>（<t:{start}:R>）"), false)
            .field("Capacity",format!("{} 人",event.capacity),true)
            .field("How to RSVP",
                "開催時刻までボタンで回答を変更できます。回答者は一覧に表示されます。満席の場合は先着順でキャンセル待ちになります。",
                false);
        for (i, label) in LABELS.iter().enumerate() {
            card = card.button(event.round.button(label, actions::rsvp, i));
        }
        card = card.button(event.round.button("回答を確認", actions::rsvp, 4));
        save(&event, card)
    }

    #[button(
        id = "attendance.rsvp.v1",
        uses = "storage.channel",
        uses = "discord.actor"
    )]
    fn rsvp(ctx: &Context) -> Reply {
        let Some(mut event) = read::<Event>(ctx)? else {
            return expired();
        };
        let Some(choice) = event.round.selection(ctx) else {
            return expired();
        };
        let user = actor(ctx)?;
        if choice == 4 {
            let response = event
                .groups()
                .iter()
                .find_map(|(label, people)| {
                    people
                        .iter()
                        .position(|&id| id == user)
                        .map(|i| format!("{label}　{} 番目", i + 1))
                })
                .unwrap_or_else(|| "未回答".to_owned());
            return event
                .card()
                .field("Your RSVP", response, false)
                .into_response();
        }
        if choice != 3
            && event.groups().iter().map(|(_, g)| g.len()).sum::<usize>() >= LIMIT
            && !event.groups().iter().any(|(_, g)| g.contains(&user))
        {
            return full();
        }
        let result = event.respond(user, choice);
        save(&event, event.card().field("Your RSVP", result, false))
    }

    /// 出欠とキャンセル待ちの一覧を 20 人ずつ表示します。
    #[command(path = "attendance list", uses = "storage.channel")]
    fn list(
        ctx: &Context,
        #[arg("ページ番号（1 から）", min = 1, max = 50)] page: Option<i64>,
    ) -> Reply {
        let Some(event) = read::<Event>(ctx)? else {
            return missing();
        };
        let page = page.unwrap_or(1) as usize;
        let groups = event.groups();
        let pages = groups
            .iter()
            .map(|(_, g)| g.len())
            .sum::<usize>()
            .div_ceil(PAGE)
            .max(1);
        if page > pages {
            return info("Invalid Page", format!("1〜{pages} の範囲で指定できます。"));
        }
        let mut names = groups
            .into_iter()
            .flat_map(|(label, g)| {
                g.iter()
                    .enumerate()
                    .map(move |(i, &id)| format!("{label} {}　{}", i + 1, mention(id)))
            })
            .skip((page - 1) * PAGE)
            .take(PAGE)
            .collect::<Vec<_>>()
            .join("\n");
        if names.is_empty() {
            names = "まだ回答はありません。".into();
        }
        event
            .card()
            .field(format!("Responses  ·  {page} / {pages}"), names, false)
            .into_response()
    }

    /// 作成者または管理者が出欠の受付を終了します。回答一覧は引き続き確認できます。
    #[command(
        path = "attendance close",
        uses = "storage.channel",
        uses = "discord.actor"
    )]
    fn close(ctx: &Context) -> Reply {
        let Some(mut event) = read::<Event>(ctx)? else {
            return missing();
        };
        if !event.round.manages(ctx)? {
            return denied();
        }
        event.round.deadline = event.round.deadline.min(now());
        save(&event, event.card())
    }
}
