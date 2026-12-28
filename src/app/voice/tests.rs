// A real gateway and two Wasm plugins, with only Lite and Discord replaced.
use crate::{
    Reply,
    app::{Origin, testing::official},
    discord::voice::playback,
    official::tests::{WAV, voice_api},
};
use anyhow::Result;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::Query,
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use songbird::input::codecs::{get_codec_registry, get_probe};
use std::{collections::HashMap, convert::Infallible, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Notify, time::timeout};

async fn serve(router: Router) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Ok(format!("http://{address}"))
}

#[test]
fn discord_system_notices_are_opt_in_and_ignore_other_bots() {
    let mut msg: super::Message = serde_json::from_value(json!({
        "id":"1","channel_id":"10","guild_id":"2","type":6,
        "author":{"id":"7","username":"hana","global_name":"はな","discriminator":"0"},
        "content":"", "timestamp":"2026-01-01T00:00:00.000000+00:00","tts":false,
        "mention_everyone":false,"mentions":[],"mention_roles":[],
        "attachments":[],"embeds":[],"pinned":false
    }))
    .unwrap();
    assert!(super::message_text(&msg, false).is_none());
    assert_eq!(
        super::message_text(&msg, true).as_deref(),
        Some("はなさんがメッセージをピン留めしました。")
    );
    msg.author.bot = true;
    assert!(super::message_text(&msg, true).is_none());
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn speech_reaches_songbird_before_synthesis_finishes() -> Result<()> {
    let gate = Arc::new(Notify::new());
    let release = gate.clone();
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let engine = serve(
        Router::new()
            .route(
                "/speakers",
                get(|| async { Json(json!([{"name":"A","styles":[{"name":"B","id":7}]}])) }),
            )
            .route(
                "/audio_query",
                post(move |Query(params): Query<HashMap<String, String>>| {
                    let text = params["text"].clone();
                    sent.send(text.clone()).unwrap();
                    async move { Json(json!({"phrase":text})) }
                }),
            )
            .route(
                "/streaming_synthesis",
                post(
                    move |Query(params): Query<HashMap<String, String>>,
                          Json(query): Json<Value>| {
                        let gate = gate.clone();
                        async move {
                            if params["speaker"] == "1" {
                                return Body::from(WAV);
                            }
                            assert_eq!(params["speaker"], "7");
                            assert_eq!(params["segment_length"], "0.16");
                            assert_eq!(query["prePhonemeLength"], 0.0);
                            assert_eq!(query["speedScale"], 1.5);
                            if query["phrase"] == "さむずあっぷ" {
                                let mut end = WAV[..44].to_vec();
                                end[4..8].copy_from_slice(&19236u32.to_le_bytes());
                                end[40..44].copy_from_slice(&19200u32.to_le_bytes());
                                end.extend_from_slice(&8192i16.to_le_bytes().repeat(9600));
                                return Body::from(end);
                            }
                            let mut head = WAV[..44].to_vec();
                            head[4..8].copy_from_slice(&38436u32.to_le_bytes());
                            head[40..44].copy_from_slice(&38400u32.to_le_bytes());
                            // Gate all but the first 20 ms, split across arbitrary HTTP chunks.
                            head.extend_from_slice(&[0, 64, 0, 32].repeat(4800));
                            let prefix = stream::iter([
                                head[..7].to_vec(),
                                head[7..45].to_vec(),
                                head[45..44 + 3840].to_vec(),
                            ]);
                            let tail = stream::once(async move {
                                gate.notified().await;
                                head[44 + 3840..]
                                    .iter()
                                    .copied()
                                    .chain((-16384i16).to_le_bytes().repeat(9600))
                                    .collect::<Vec<_>>()
                            });
                            Body::from_stream(prefix.chain(tail).map(Ok::<_, Infallible>))
                        }
                    },
                ),
            ),
    )
    .await?;
    let base = serve(voice_api(engine.parse()?)).await?;
    let dir = tempfile::tempdir()?;
    let (app, _) = official(dir.path(), &base, &["voicevox", "voice-channel"]).await?;
    app.change(
        42,
        &app.view(42)?.revision,
        "voice-channel",
        crate::app::Change::Settings(
            [("dictionary".into(), "猫=ねこ;猫舌=ねこじた;犬=いぬ".into())].into(),
        ),
    )?;
    let source = app.discord_commands(42).remove(0).1;
    let origin = |user| Origin::Discord {
        user,
        channel: 10,
        source: &source,
        can_manage: user == 1,
        elapsed: 1,
        attachment_limit: 1024,
    };
    let set = |user, shared: bool, reading: &str| {
        app.run(
            42,
            origin(user),
            "vc dict set",
            [
                ("word".into(), "猫".into()),
                ("reading".into(), reading.into()),
                ("shared".into(), shared.to_string()),
            ]
            .into(),
        )
    };
    let Reply::Text(denied) = set(2, true, "誤").await? else {
        panic!()
    };
    assert!(denied.contains("管理権限"));
    set(1, true, "にゃん").await?;
    set(2, false, "にゃー").await?;
    let (_, choices) = app
        .complete(
            42,
            origin(2),
            "vc dict delete",
            [("word".into(), "にゃ".into())].into(),
            "word".into(),
        )
        .await?;
    assert_eq!(choices, vec![("猫 → にゃー".into(), "猫".into())]);
    app.run(
        42,
        origin(2),
        "vc speaker",
        [
            ("speaker".into(), "A".into()),
            ("style".into(), "B".into()),
            ("speed".into(), "1.5".into()),
        ]
        .into(),
    )
    .await?;
    let Reply::Embed { embed, .. } = app
        .run(42, origin(2), "vc status", Default::default())
        .await?
    else {
        panic!()
    };
    assert_eq!(embed.description.as_deref(), Some("A / B"));
    assert!(embed.fields.iter().any(|f| f.value == "1.50 倍"));
    let (mut sub, actor, ..) = app.command(42, origin(1), "vc join")?;
    let (progress, mut reports) = tokio::sync::mpsc::channel(1);
    sub.turn = Some(Arc::new(crate::app::Turn {
        progress: Some(progress),
        ..Default::default()
    }));
    let (reply, _) = app
        .execute(
            42,
            &mut sub,
            &actor,
            Default::default(),
            super::Destination::Attachment(1024),
        )
        .await?;
    assert!(matches!(
        reply,
        super::Output::Voice(super::VoiceAction::Listen {
            announcements: true,
            replies: true
        })
    ));
    // Discord waits for the progress channel to close before sending the final
    // reply. The subscription must stay live for subsequent speech.
    assert_eq!(timeout(Duration::from_secs(1), reports.recv()).await?, None);
    let mut audio = timeout(
        Duration::from_secs(5),
        app.message_audio(42, &sub, 2, "猫と猫舌。👍".into()),
    )
    .await??
    .unwrap();
    assert_eq!(requests.try_recv()?, "にゃーとねこじた。");
    let (input, feed) = timeout(Duration::from_secs(2), playback(&mut audio.pcm)).await??;
    let mut input = input
        .make_playable_async(get_codec_registry(), get_probe())
        .await?;
    let parsed = input.parsed_mut().unwrap();
    let mut packet = || -> Result<Bytes> {
        let packet = parsed.format.next_packet()?;
        parsed.decoder.decode(&packet)?;
        Ok(Bytes::copy_from_slice(packet.buf()))
    };
    let positive = [0.5f32.to_le_bytes(), 0.25f32.to_le_bytes()]
        .concat()
        .repeat(960);
    assert_eq!(packet()?, positive);
    // The gateway's one slot must remain held during a live response body.
    let speak = || {
        app.run(
            42,
            origin(1),
            "speak",
            [("text".into(), "猫と犬".into())].into(),
        )
    };
    assert!(
        speak()
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("混み合って")
    );
    release.notify_one();
    timeout(Duration::from_secs(3), feed).await??;
    assert_eq!(requests.try_recv()?, "さむずあっぷ");
    for _ in 0..4 {
        assert_eq!(packet()?, positive);
    }
    for _ in 0..5 {
        assert_eq!(packet()?, (-0.5f32).to_le_bytes().repeat(1920));
    }
    for _ in 0..5 {
        assert_eq!(packet()?, 0.25f32.to_le_bytes().repeat(1920));
    }
    assert!(packet().is_err());
    drop(audio);
    // The other author uses the default speaker, and /speak still returns a file.
    let Reply::Attachments(files) = speak().await? else {
        panic!()
    };
    assert_eq!(files[0].bytes, WAV);
    assert_eq!(requests.try_recv()?, "にゃんといぬ");
    app.run(42, origin(2), "vc reset", Default::default())
        .await?;
    let Reply::Text(list) = app
        .run(42, origin(2), "vc dict list", Default::default())
        .await?
    else {
        panic!()
    };
    assert!(list.contains("猫 → にゃー"));
    app.run(
        42,
        origin(2),
        "vc dict delete",
        [("word".into(), "猫".into())].into(),
    )
    .await?;
    let Reply::Text(list) = app
        .run(42, origin(2), "vc dict list", Default::default())
        .await?
    else {
        panic!()
    };
    assert!(list.contains("空です"));
    Ok(())
}
