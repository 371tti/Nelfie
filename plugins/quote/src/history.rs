use nelfie_sdk::{Context, Embed};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const LIMIT: u16 = 100;

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct Entry {
    pub quoted_at: u64,
    pub posts: Vec<Post>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct Post {
    pub message_id: String,
    pub author_id: String,
    pub display: String,
    pub username: String,
    pub content: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// 本文の部分一致。発言者も指定した場合は同一の投稿で照合。
    #[schemars(length(min = 1, max = 80))]
    pub keyword: Option<String>,
    /// 発言者の Discord ユーザー ID。
    #[schemars(regex(pattern = "^[1-9][0-9]{0,19}$"))]
    pub author_id: Option<String>,
    /// 続きを読むときだけ前回の next_offset を指定。
    #[schemars(range(min = 0, max = 99))]
    pub offset: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
pub struct Page {
    total: usize,
    next_offset: Option<usize>,
    entries: Vec<Entry>,
}

fn search(
    ctx: &Context,
    author: Option<&str>,
    keyword: Option<&str>,
) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<Entry> = ctx
        .channel
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|e| format!("引用履歴を読み込めませんでした。{e}"))?
        .unwrap_or_default();
    let term = keyword.map(|k| k.trim().to_lowercase());
    if term.as_deref() == Some("") {
        return Err("キーワードを入力してください。".into());
    }
    entries.retain(|entry| {
        entry.posts.iter().any(|post| {
            author.is_none_or(|id| id == post.author_id)
                && term
                    .as_ref()
                    .is_none_or(|s| post.content.to_lowercase().contains(s))
        })
    });
    Ok(entries)
}

pub fn page(ctx: &Context, query: Query) -> Result<Page, String> {
    let entries = search(ctx, query.author_id.as_deref(), query.keyword.as_deref())?;
    let total = entries.len();
    let offset = query.offset.unwrap_or_default();
    // Return entire conversations within Chat's 8 KiB tool result limit.
    let mut page = Page {
        total,
        next_offset: None,
        entries: entries.into_iter().skip(offset).take(5).collect(),
    };
    loop {
        let end = offset + page.entries.len();
        page.next_offset = (end < total).then_some(end);
        if serde_json::to_vec(&page).map_err(|e| e.to_string())?.len() <= 8192 {
            return Ok(page);
        }
        if page.entries.len() == 1 {
            return Err("引用が長すぎて Chat に渡せません。".into());
        }
        page.entries.pop();
    }
}

pub fn list(
    ctx: &Context,
    number: usize,
    author: Option<nelfie_sdk::UserId>,
    keyword: Option<String>,
) -> Result<Embed, String> {
    let id = author.map(|user| user.0.to_string());
    let entries = search(ctx, id.as_deref(), keyword.as_deref())?;
    let total = entries.len();
    if total == 0 {
        return Ok(Embed::new("引用履歴").description("該当する引用はありません。"));
    }
    let entry = entries
        .get(number - 1)
        .ok_or_else(|| format!("1〜{total} の番号を指定してください。"))?;
    let mut embed = Embed::new(format!("引用履歴　{number} / {total}"))
        .description(format!("<t:{}:f> に引用", entry.quoted_at));
    for post in &entry.posts {
        // Discord limits a field to 1024 UTF-16 units. Split astral characters safely.
        let mut content = post.content.as_str();
        while !content.is_empty() {
            let mut units = 0;
            let end = content
                .char_indices()
                .find_map(|(index, c)| {
                    units += c.len_utf16();
                    (units > 1024).then_some(index)
                })
                .unwrap_or(content.len());
            embed = embed.field(
                format!(
                    "{}　@{}　·　{}",
                    post.display, post.username, post.message_id
                ),
                &content[..end],
                false,
            );
            content = &content[end..];
        }
    }
    Ok(embed)
}
