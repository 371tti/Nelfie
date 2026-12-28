//! Shared channel records and button lifetimes for the official community plugins.
use nelfie_sdk::{Button, CommandResponse, Context, Embed, dispatch::Response};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub type Reply = Result<CommandResponse, String>;
pub const LIMIT: usize = 1000;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoArgs {}

pub fn now() -> u64 {
    nelfie_sdk::unix_time().as_secs()
}

// Discord IDs are nonzero. Web previews use a separate channel and a single test user.
pub fn actor(ctx: &Context) -> Result<u64, String> {
    Ok(ctx.actor_id()?.map_or(0, |user| user.0))
}

pub fn mention(id: u64) -> String {
    if id == 0 {
        "テストユーザー".into()
    } else {
        format!("<@{id}>")
    }
}

pub fn read<T: DeserializeOwned>(ctx: &Context) -> Result<Option<T>, String> {
    ctx.channel
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| format!("保存データを読み込めませんでした。{e}"))
}

pub fn save(data: &impl Serialize, card: Embed) -> Reply {
    card.save_channel(serde_json::to_string(data).map_err(|e| e.to_string())?)
}

pub fn info(title: &str, message: impl Into<String>) -> Reply {
    Embed::new(title).description(message).into_response()
}

pub fn restricted(ctx: &Context) -> Result<bool, String> {
    Ok(!ctx.can_manage && ctx.setting("managers_only")? == "true")
}

pub fn denied() -> Reply {
    info(
        "管理権限が必要です",
        "作成者かチャンネルの管理権限を持つ人が操作できます。",
    )
}

pub fn expired() -> Reply {
    info(
        "受付は終了しました",
        "このボタンは現在の募集には使えません。最新の投稿をご確認ください。",
    )
}

pub fn full() -> Reply {
    info(
        "参加人数が上限に達しました",
        format!("1 件につき {LIMIT} 人まで登録できます。"),
    )
}

#[derive(Serialize, Deserialize)]
pub struct Round {
    id: u64,
    owner: u64,
    pub deadline: u64,
}

impl Round {
    pub fn new(ctx: &Context, deadline: u64) -> Result<Self, String> {
        Ok(Self {
            id: nelfie_sdk::random_u64(),
            owner: actor(ctx)?,
            deadline,
        })
    }

    pub fn manages(&self, ctx: &Context) -> Result<bool, String> {
        Ok(ctx.can_manage || self.owner == actor(ctx)?)
    }

    pub fn open(&self) -> bool {
        now() < self.deadline
    }

    pub fn timing(&self) -> String {
        format!("<t:{0}:f>（<t:{0}:R>）", self.deadline)
    }

    pub fn button(&self, label: &str, action: &str, index: usize) -> Button {
        let ttl = self.deadline.saturating_sub(now()).max(1) as u32;
        Button::new(label, action, ttl)
            .state(format!("{}:{index}", self.id))
            .everyone()
    }

    // Old controls must never mutate a replacement in the same channel.
    pub fn selection(&self, ctx: &Context) -> Option<usize> {
        let state = ctx.state();
        let (id, index) = state.split_once(':')?;
        if !self.open() || id.parse::<u64>().ok()? != self.id {
            return None;
        }
        index.parse().ok()
    }
}
