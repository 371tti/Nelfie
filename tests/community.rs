//! Exercise packaged SDK guests through the same channel and actor boundary as Discord.
use anyhow::Result;
use nelfie::{
    App, Reply,
    app::{Actor, Change, Delivery, Origin},
    author,
    config::Values,
    package, policy,
    runtime::Runtime,
};
use std::{fs, path::Path};

fn install(name: &str) -> Result<(tempfile::TempDir, App)> {
    let dir = tempfile::tempdir()?;
    let app = App::open(dir.path().into(), &[7], false, Default::default())?;
    let path = Path::new("plugins").join(name);
    let wasm = author::build(&path)?;
    let bytes = package::pack(
        &Runtime::new()?,
        &wasm,
        Some(&fs::read_to_string(path.join("config.yaml"))?),
    )?;
    let manifest = app.inspect(&bytes)?.manifest;
    let grants = policy::required(&manifest);
    assert_eq!(
        grants,
        ["storage.channel", "discord.actor", "discord.buttons"]
            .map(String::from)
            .into()
    );
    app.install(
        7,
        &app.view(7)?.revision,
        &bytes,
        Delivery::Local {
            digest: package::digest(&bytes),
            grants,
        },
        Values::new(),
        Values::new(),
    )?;
    app.change(7, &app.view(7)?.revision, name, Change::Enable)?;
    Ok((dir, app))
}

struct Card {
    text: String,
    buttons: Vec<String>,
}

fn card(reply: Reply) -> Card {
    let Reply::Embed { embed, buttons } = reply else {
        panic!("expected an embed")
    };
    Card {
        text: nelfie::embed_text(&embed),
        buttons: buttons.into_iter().map(|item| item.custom_id).collect(),
    }
}

async fn run(
    app: &App,
    user: u64,
    channel: u64,
    command: &str,
    options: &[(&str, &str)],
) -> Result<Card> {
    let origin = Origin::Discord {
        source: &app.discord_commands(7)[0].1,
        user,
        channel,
        elapsed: 1,
        attachment_limit: 1024,
        can_manage: user == 1,
    };
    let values = options.iter().map(|&(k, v)| (k.into(), v.into())).collect();
    Ok(card(app.run(7, origin, command, values).await?))
}
async fn click(app: &App, user: u64, id: &str) -> Result<String> {
    Ok(card(app.interact(7, Actor::Discord(user), id, None).await?).text)
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn poll_votes_survive_restart_and_do_not_cross_channels_or_rounds() -> Result<()> {
    let (dir, app) = install("poll")?;
    let args = [
        ("question", "ランチ"),
        ("choices", "カレー | ラーメン | 寿司"),
    ];
    let start = run(&app, 2, 11, "poll create", &args).await?;
    assert_eq!(start.buttons.len(), 3, "{}", start.text);
    assert!(
        run(&app, 2, 11, "poll create", &args)
            .await?
            .buttons
            .is_empty()
    );
    let vote = |id| click(&app, id, &start.buttons[1]);
    futures_util::future::try_join_all((20..26).map(vote)).await?;
    assert!(
        run(&app, 3, 11, "poll close", &[])
            .await?
            .text
            .contains("Permission Required")
    );
    assert!(
        run(&app, 3, 12, "poll results", &[])
            .await?
            .text
            .contains("ありません")
    );
    drop(app);
    let app = App::open(dir.path().into(), &[7], false, Default::default())?;
    click(&app, 20, &start.buttons[1]).await?;
    click(&app, 21, &start.buttons[0]).await?;
    let result = run(&app, 2, 11, "poll close", &[]).await?.text;
    assert!(
        result.contains("4 票")
            && result.contains("1 票")
            && result.contains("5 人")
            && !result.contains("<@"),
        "{result}"
    );
    let next = run(&app, 3, 11, "poll create", &args).await?;
    assert_eq!(next.buttons.len(), 3);
    assert!(
        click(&app, 21, &start.buttons[2])
            .await?
            .contains("Registration Closed")
    );
    assert!(
        run(&app, 3, 11, "poll results", &[])
            .await?
            .text
            .contains("0 人")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn giveaway_rejects_early_draw_and_duplicate_entries() -> Result<()> {
    let (_dir, app) = install("giveaway")?;
    let args = [("prize", "記念品"), ("minutes", "1")];
    assert!(
        run(&app, 2, 11, "giveaway start", &args)
            .await?
            .buttons
            .is_empty()
    );
    let card = run(&app, 1, 11, "giveaway start", &args).await?;
    assert_eq!(card.buttons.len(), 3, "{}", card.text);
    let join = &card.buttons[0];
    click(&app, 3, join).await?;
    assert!(click(&app, 3, join).await?.contains("Already Entered"));
    click(&app, 4, join).await?;
    click(&app, 4, &card.buttons[1]).await?;
    assert!(
        run(&app, 4, 11, "giveaway draw", &[])
            .await?
            .text
            .contains("Giveaway Still Open")
    );
    assert!(
        run(&app, 4, 11, "giveaway cancel", &[])
            .await?
            .text
            .contains("Permission Required")
    );
    assert!(
        run(&app, 4, 11, "giveaway status", &[])
            .await?
            .text
            .contains("Entrants　1 人")
    );
    run(&app, 1, 11, "giveaway cancel", &[]).await?;
    assert!(click(&app, 4, join).await?.contains("Registration Closed"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn attendance_keeps_queue_order_on_repeats_and_promotes_on_change() -> Result<()> {
    let (_dir, app) = install("attendance")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let date = chrono::DateTime::from_timestamp(now + 86400 + 9 * 3600, 0)
        .unwrap()
        .format("%Y-%m-%d %H:%M")
        .to_string();
    let event = run(
        &app,
        8,
        11,
        "attendance create",
        &[("title", "お花見"), ("start", &date), ("capacity", "1")],
    )
    .await?;
    assert!(
        event
            .text
            .contains(&format!("<t:{}:F>", (now + 86400) / 60 * 60)),
        "{}",
        event.text
    );
    let join = &event.buttons[0];
    click(&app, 20, join).await?;
    click(&app, 21, join).await?;
    click(&app, 22, join).await?;
    assert!(click(&app, 21, join).await?.contains("待ち 1 番目"));
    click(&app, 20, &event.buttons[1]).await?;
    let list = run(&app, 20, 11, "attendance list", &[]).await?.text;
    assert!(
        list.contains("参加 1　<@21>")
            && list.contains("未定 1　<@20>")
            && list.contains("待ち 1　<@22>"),
        "{list}"
    );
    run(&app, 1, 11, "attendance close", &[]).await?;
    assert!(
        click(&app, 22, &event.buttons[3])
            .await?
            .contains("Registration Closed")
    );
    Ok(())
}
