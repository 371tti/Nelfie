// Exercise both real Wasm components, including the host's secret handling,
// but never contact a paid provider.
use crate::{
    App, Reply,
    app::testing::{artifact, official},
    app::{Change, Delivery, Origin},
    config::Values,
    policy,
};
use anyhow::Result;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde_json::{Value, json};
use std::{future::pending, sync::Arc};
use tokio::sync::{Notify, mpsc};

fn install(app: &App, zip: &[u8], providers: Values) -> Result<()> {
    let pkg = app.inspect(zip)?;
    let delivery = Delivery::Local {
        digest: pkg.digest,
        grants: policy::required(&pkg.manifest),
    };
    app.install(
        42,
        &app.view(42)?.revision,
        zip,
        delivery,
        Values::new(),
        providers,
    )
}

fn command(user: u64, channel: u64, source: &str) -> Origin<'_> {
    Origin::Discord {
        user,
        channel,
        can_manage: user == 1,
        source,
        elapsed: 1,
        attachment_limit: 1024,
    }
}

async fn run(
    app: &App,
    user: u64,
    channel: u64,
    name: &str,
    args: &[(&str, &str)],
) -> Result<String> {
    let revision = app.discord_commands(42).remove(0).1;
    let args = args.iter().map(|&(k, v)| (k.into(), v.into())).collect();
    let Reply::Text(text) = app
        .run(42, command(user, channel, &revision), name, args)
        .await?
    else {
        panic!()
    };
    Ok(text)
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn chat_isolated_histories_permissions_and_secret() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/responses", listener.local_addr()?);
    let (tx, mut requests) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    let server = Router::new().route(
        "/v1/responses",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let gate = gate.clone();
            let tx = tx.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer test-only-secret");
                assert!(!body.to_string().contains("test-only-secret"));
                assert_eq!(body["store"], false);
                assert_eq!(body["max_output_tokens"], 1024);
                let last = body["input"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                tx.send(body).unwrap();
                if last == "wait" {
                    gate.notified().await;
                }
                if last == "fail" {
                    return Err((StatusCode::UNAUTHORIZED, "sensitive upstream error"));
                }
                Ok(Json(
                    json!({"status":"completed","output":[{"type":"reasoning"},{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":format!("応答 {last}")}]}]}),
                ))
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let open = || -> Result<App> {
        let mut app = App::open(dir.path().into(), &[42], false, Default::default())?;
        Arc::get_mut(&mut app.0).unwrap().responses.endpoint = endpoint.parse()?;
        Ok(app)
    };
    let app = open()?;
    install(&app, &artifact("openai-provider")?, Values::new())?;
    let change = |id, update| app.change(42, &app.view(42)?.revision, id, update);
    assert!(change("openai-provider", Change::Enable).is_err());
    change(
        "openai-provider",
        Change::Settings(
            [
                ("api_key".into(), "test-only-secret".into()),
                ("models".into(), "first, second".into()),
            ]
            .into(),
        ),
    )?;
    change("openai-provider", Change::Enable)?;
    install(
        &app,
        &artifact("chat")?,
        [("openai-provider/text@3".into(), "openai-provider".into())].into(),
    )?;
    change("chat", Change::Enable)?;
    assert!(!serde_json::to_string(&app.view(42)?)?.contains("test-only-secret"));
    assert!(!String::from_utf8(app.0.storage.read(42)?.unwrap())?.contains("test-only-secret"));
    let source = app.discord_commands(42).remove(0).1;
    let (_, choices) = app
        .complete(
            42,
            command(1, 10, &source),
            "chat model set",
            [("model".into(), "sec".into())].into(),
            "model".into(),
        )
        .await?;
    assert_eq!(choices, [("second".into(), "second".into())]);
    assert!(requests.is_empty());
    run(&app, 2, 10, "chat enable", &[]).await?;
    assert!(
        app.mention(42, 10, 2, "skip".into(), pending())
            .await?
            .is_none()
    );
    run(&app, 1, 10, "chat enable", &[]).await?;
    run(&app, 1, 10, "chat model set", &[("model", "second")]).await?;
    run(&app, 1, 10, "chat prompt", &[("text", "custom")]).await?;
    run(&app, 2, 10, "chat prompt", &[("text", "forbidden")]).await?;
    let turn = crate::app::Turn::default();
    let display = turn.display.clone();
    let revision = app.discord_commands(42).remove(0).1;
    let answer = app
        .run_turn(
            42,
            command(2, 10, &revision),
            "chat ask",
            [("message".into(), "個人".into())].into(),
            Some(turn),
        )
        .await?;
    assert!(matches!(answer,Reply::Text(t) if t=="応答 個人"));
    assert!(
        matches!(display.get(),Some(crate::runtime::Presentation::Subtext(text)) if text.starts_with("model: second time: "))
    );
    let req = requests.try_recv()?;
    assert_eq!(req["instructions"], "custom");
    assert_eq!(req["model"], "second");
    assert!(
        run(&app, 2, 10, "chat ask", &[("message", "fail")])
            .await
            .unwrap_err()
            .to_string()
            .contains("API キー")
    );
    requests.try_recv()?;
    drop(app);
    let app = open()?;
    for (user, channel, len) in [(2, 10, 3), (1, 10, 1), (2, 11, 1)] {
        run(&app, user, channel, "chat ask", &[("message", "続き")]).await?;
        let req = requests.try_recv()?;
        assert_eq!(req["input"].as_array().unwrap().len(), len);
        if len == 3 {
            assert_eq!(req["input"][1]["content"], "応答 個人");
        }
    }
    assert!(
        app.mention(42, 11, 2, "skip".into(), pending())
            .await?
            .is_none()
    );
    for (user, len) in [(2, 1), (1, 3)] {
        assert!(
            matches!(app.mention(42, 10, user, "共有".into(),pending()).await?,Some(Reply::Text(text)) if text=="応答 共有")
        );
        let req = requests.try_recv()?;
        assert_eq!(req["input"].as_array().unwrap().len(), len);
        assert!(!req.to_string().contains("個人"));
    }
    let busy = app.clone();
    let (started, indicator) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        busy.mention(42, 10, 3, "wait".into(), async move {
            started.send(()).unwrap();
            pending().await
        })
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), indicator).await??;
    tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
        .await?
        .unwrap();
    run(&app, 1, 10, "chat clear", &[]).await?;
    release.notify_one();
    assert!(task.await?.is_err());
    let revision = app.discord_commands(42).remove(0).1;
    let Reply::Embed { embed, .. } = app
        .run(42, command(1, 10, &revision), "chat status", Values::new())
        .await?
    else {
        panic!()
    };
    assert!(
        embed
            .fields
            .iter()
            .any(|f| f.name == "Shared History" && f.value == "0 往復")
    );
    // A second request in this channel must wait for the preceding exchange.
    // A private conversation in the same channel must still make progress.
    let busy = app.clone();
    let first =
        tokio::spawn(async move { busy.mention(42, 10, 6, "wait".into(), pending()).await });
    requests.recv().await.unwrap();
    let busy = app.clone();
    let queued =
        tokio::spawn(async move { busy.mention(42, 10, 7, "queued".into(), pending()).await });
    assert_eq!(
        run(&app, 8, 10, "chat ask", &[("message", "parallel")]).await?,
        "応答 parallel"
    );
    assert_eq!(requests.try_recv()?["input"][0]["content"], "parallel");
    assert!(!queued.is_finished());
    release.notify_one();
    first.await??;
    queued.await??;
    let req = requests.try_recv()?;
    assert_eq!(req["input"][1]["content"], "応答 wait");
    assert_eq!(req["input"][2]["content"], "queued");
    run(&app, 1, 10, "chat clear", &[]).await?;
    run(&app, 1, 10, "chat disable", &[]).await?;
    assert!(
        app.mention(42, 10, 1, "skip".into(), pending())
            .await?
            .is_none()
    );
    // A full input and model reply must fit Discord and the Wasm budget
    // even once the rolling history is full.
    let long = "あ".repeat(2000);
    for n in 0..6 {
        let reply = run(&app, 4, 10, "chat ask", &[("message", &long)]).await?;
        assert_eq!(reply.encode_utf16().count(), 2000);
        assert!(reply.ends_with('…'));
        let input = requests.try_recv()?;
        assert_eq!(input["input"].as_array().unwrap().len(), 1 + 2 * n.min(2));
    }
    let error = run(&app, 4, 10, "chat ask", &[("message", "extra")])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("生成回数"));
    run(&app, 4, 10, "chat ask", &[("reset", "true")]).await?;
    // Pinned context is user input, never a system instruction. Editing it is local.
    run(&app, 5, 10, "chat context", &[("text", "個人の前提")]).await?;
    run(
        &app,
        1,
        10,
        "chat context",
        &[("shared", "true"), ("text", "共有の前提")],
    )
    .await?;
    assert!(
        run(
            &app,
            5,
            10,
            "chat context",
            &[("shared", "true"), ("clear", "true")]
        )
        .await?
        .contains("管理権限")
    );
    assert!(
        !run(&app, 5, 11, "chat context", &[])
            .await?
            .contains("個人の前提")
    );
    assert!(
        !run(&app, 6, 10, "chat context", &[])
            .await?
            .contains("個人の前提")
    );
    run(&app, 1, 10, "chat enable", &[]).await?;
    assert!(requests.is_empty());
    drop(app);
    let app = open()?;
    run(&app, 5, 10, "chat ask", &[("message", "続き")]).await?;
    let req = requests.try_recv()?;
    assert_eq!(req["instructions"], "custom");
    assert_eq!(req["input"][0]["role"], "user");
    assert!(
        req["input"][0]["content"]
            .as_str()
            .unwrap()
            .contains("個人の前提")
    );
    assert!(!req.to_string().contains("共有の前提"));
    app.mention(42, 10, 5, "続き".into(), pending()).await?;
    let req = requests.try_recv()?;
    assert!(
        req["input"][0]["content"]
            .as_str()
            .unwrap()
            .contains("共有の前提")
    );
    assert!(!req.to_string().contains("個人の前提"));
    run(&app, 5, 10, "chat context", &[("clear", "true")]).await?;
    let status = run(&app, 5, 10, "chat context", &[]).await?;
    assert!(status.contains("1 往復") && !status.contains("個人の前提"));
    run(&app, 5, 10, "chat context", &[("text", "再設定")]).await?;
    run(
        &app,
        5,
        10,
        "chat ask",
        &[("message", "新しい話"), ("reset", "true")],
    )
    .await?;
    assert_eq!(
        requests.try_recv()?["input"],
        json!([{"role":"user","content":"新しい話"}])
    );
    run(&app, 1, 10, "chat clear", &[]).await?;
    assert!(
        !run(&app, 5, 10, "chat context", &[("shared", "true")])
            .await?
            .contains("共有の前提")
    );
    assert!(requests.is_empty());
    Ok(())
}

fn install_chat(app: &App) -> Result<()> {
    let change = |id, update| app.change(42, &app.view(42)?.revision, id, update);
    install(app, &artifact("openai-provider")?, Values::new())?;
    change(
        "openai-provider",
        Change::Settings([("api_key".into(), "test-only-secret".into())].into()),
    )?;
    change("openai-provider", Change::Enable)?;
    install(
        app,
        &artifact("chat")?,
        [("openai-provider/text@3".into(), "openai-provider".into())].into(),
    )?;
    change(
        "chat",
        Change::Settings([("history_turns".into(), "2".into())].into()),
    )?;
    change("chat", Change::Enable)?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn internal_memory_is_scoped_and_committed_with_the_answer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/responses", listener.local_addr()?);
    let (tx, mut requests) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let release = gate.clone();
    let server = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
        let gate = gate.clone();
        let tx = tx.clone();
        async move {
            let last = body["input"].as_array().unwrap().last().unwrap();
            tx.send(body.clone()).unwrap();
            if last["type"] == "function_call_output" {
                assert!(body.get("tools").is_none());
                if last["call_id"] == "fail" { return Err(StatusCode::BAD_REQUEST); }
                if last["call_id"] == "wait" { gate.notified().await; }
            } else if let Some(tool) = body["tools"].as_array().and_then(|tools| tools.first()) {
                assert!(tool["name"].as_str().unwrap().ends_with("_remember_user"));
                let text = last["content"].as_str().unwrap();
                let quote = if text == "bad" { "発言していない" } else { text };
                let updates = json!({"updates":[
                    {"field":"likes","quote":text,"value":format!("好み {text}")},
                    {"field":"speech","quote":quote,"value":"短文で語尾は「ね」"},
                    {"field":"response","quote":text,"value":"詳しい解説"}
                ]});
                return Ok(Json(json!({"status":"completed","output":[{
                    "type":"function_call","name":tool["name"],"call_id":text,"arguments":updates.to_string()
                }]})));
            }
            Ok(Json(json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"返答"}]}]})))
        }
    }));
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let open = || -> Result<App> {
        let mut app = App::open(dir.path().into(), &[42], false, Default::default())?;
        Arc::get_mut(&mut app.0).unwrap().responses.endpoint = endpoint.parse()?;
        Ok(app)
    };
    let app = open()?;
    install_chat(&app)?;
    run(&app, 1, 10, "chat enable", &[]).await?;
    run(&app, 2, 10, "chat memory", &[("enabled", "true")]).await?;
    run(&app, 2, 10, "chat ask", &[("message", "図が好きだね")]).await?;
    requests.try_recv()?;
    let continuation = requests.try_recv()?;
    assert_eq!(
        continuation["input"].as_array().unwrap().last().unwrap()["output"],
        r#"{"ok":true}"#
    );
    drop(app);
    let app = open()?;
    let memory = run(&app, 2, 11, "chat memory", &[]).await?;
    assert!(memory.contains("語尾") && memory.contains("詳しい解説"));
    assert!(!run(&app, 3, 10, "chat memory", &[]).await?.contains("語尾"));
    run(
        &app,
        2,
        11,
        "chat ask",
        &[("message", "続き"), ("tool", "off")],
    )
    .await?;
    let req = requests.try_recv()?;
    assert!(req.get("tools").is_none());
    assert!(
        req["input"][0]["content"]
            .as_str()
            .unwrap()
            .contains("語尾")
    );
    app.mention(42, 10, 2, "公開".into(), pending()).await?;
    let req = requests.try_recv()?;
    assert!(!req.to_string().contains("図が好き") && req.get("tools").is_none());
    run(
        &app,
        2,
        10,
        "chat memory",
        &[("enabled", "true"), ("shared", "true")],
    )
    .await?;
    app.mention(42, 10, 2, "写真".into(), pending()).await?;
    assert!(!requests.try_recv()?.to_string().contains("図が好き"));
    requests.try_recv()?;
    let public = run(&app, 2, 10, "chat memory", &[("shared", "true")]).await?;
    assert!(public.contains("写真") && !public.contains("図が好き"));
    assert_eq!(run(&app, 2, 10, "chat memory", &[]).await?, memory);
    run(&app, 2, 10, "chat memory", &[("forget", "speech")]).await?;
    let remaining = run(&app, 2, 10, "chat memory", &[]).await?;
    assert!(!remaining.contains("語尾") && remaining.contains("詳しい解説"));

    // Reject a complete patch when even one quote is absent. Failed or stale
    // generations must not commit previously staged writes either.
    run(&app, 3, 10, "chat memory", &[("enabled", "true")]).await?;
    run(&app, 3, 10, "chat ask", &[("message", "bad")]).await?;
    requests.try_recv()?;
    let bad = requests.try_recv()?;
    assert!(
        bad["input"].as_array().unwrap().last().unwrap()["output"]
            .as_str()
            .unwrap()
            .contains("error")
    );
    assert!(
        run(&app, 3, 10, "chat ask", &[("message", "fail")])
            .await
            .is_err()
    );
    requests.try_recv()?;
    requests.try_recv()?;
    assert!(
        run(&app, 3, 10, "chat memory", &[])
            .await?
            .contains("まだ記録はありません")
    );
    let busy = app.clone();
    let task =
        tokio::spawn(async move { run(&busy, 3, 10, "chat ask", &[("message", "wait")]).await });
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
            .await?
            .unwrap();
    }
    run(&app, 3, 11, "chat memory", &[("enabled", "false")]).await?;
    release.notify_one();
    assert!(task.await?.is_err());
    assert!(run(&app, 3, 10, "chat memory", &[]).await?.contains("オフ"));
    assert!(
        run(&app, 3, 10, "chat context", &[])
            .await?
            .contains("1 往復")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn profile_and_compaction_respect_history_boundaries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/responses", listener.local_addr()?);
    let (tx, mut requests) = mpsc::unbounded_channel();
    let server = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                let summary = body["instructions"].as_str().unwrap().contains("要約");
                let fail = body["input"].as_array().unwrap().last().unwrap()["content"] == "fail";
                tx.send(body).unwrap();
                if fail {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let text = if summary { "横幅は 80 mm" } else { "了解" };
                Ok(Json(
                    json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":text}]}]}),
                ))
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let open = || -> Result<App> {
        let mut app = App::open(dir.path().into(), &[42], false, Default::default())?;
        Arc::get_mut(&mut app.0).unwrap().responses.endpoint = endpoint.parse()?;
        Ok(app)
    };
    let app = open()?;
    install_chat(&app)?;
    run(&app, 2, 10, "chat profile", &[("text", "簡潔な敬語で")]).await?;
    run(&app, 2, 10, "chat context", &[("text", "見出しは青")]).await?;
    run(&app, 1, 10, "chat enable", &[]).await?;
    assert!(
        run(&app, 2, 10, "chat compact", &[("shared", "true")])
            .await?
            .contains("管理権限")
    );
    assert!(requests.is_empty());
    for message in ["横幅を 80 mm に", "次は縦幅"] {
        run(&app, 2, 10, "chat ask", &[("message", message)]).await?;
        let body = requests.try_recv()?;
        assert!(
            !body["instructions"]
                .as_str()
                .unwrap()
                .contains("簡潔な敬語で")
        );
        assert!(
            body["input"][0]["content"]
                .as_str()
                .unwrap()
                .contains("簡潔な敬語で")
        );
        assert!(
            body["input"][1]["content"]
                .as_str()
                .unwrap()
                .contains("見出しは青")
        );
    }
    run(&app, 2, 10, "chat compact", &[]).await?;
    let request = requests.try_recv()?;
    assert!(request.get("tools").is_none());
    let transcript: Value = serde_json::from_str(request["input"][0]["content"].as_str().unwrap())?;
    assert_eq!(
        transcript,
        json!({"previous_summary":"","turns":[["横幅を 80 mm に","了解"]]})
    );
    run(&app, 3, 10, "chat ask", &[("message", "他の人")]).await?;
    assert_eq!(
        requests.try_recv()?["input"],
        json!([{"role":"user","content":"他の人"}])
    );
    app.mention(42, 10, 2, "共有".into(), pending()).await?;
    assert_eq!(
        requests.try_recv()?["input"],
        json!([{"role":"user","content":"共有"}])
    );
    drop(app);
    let app = open()?;
    run(&app, 2, 11, "chat ask", &[("message", "別チャンネル")]).await?;
    let req = requests.try_recv()?;
    assert_eq!(req["input"].as_array().unwrap().len(), 2);
    assert!(
        req["input"][0]["content"]
            .as_str()
            .unwrap()
            .contains("簡潔な敬語で")
    );
    run(&app, 2, 10, "chat ask", &[("message", "縦は 60 mm")]).await?;
    let req = requests.try_recv()?;
    assert!(
        req["input"][0]["content"]
            .as_str()
            .unwrap()
            .contains("横幅は 80 mm")
    );
    assert_eq!(req["input"][3]["content"], "次は縦幅");
    assert_eq!(req["input"][4]["content"], "了解");
    app.change(
        42,
        &app.view(42)?.revision,
        "chat",
        Change::Settings([("auto_compact".into(), "true".into())].into()),
    )?;
    let before = run(&app, 2, 10, "chat context", &[]).await?;
    // Even when the extra generation succeeds, a failed answer must not advance history.
    assert!(
        run(&app, 2, 10, "chat ask", &[("message", "fail")])
            .await
            .is_err()
    );
    let request = requests.try_recv()?;
    let transcript: Value = serde_json::from_str(request["input"][0]["content"].as_str().unwrap())?;
    assert_eq!(
        transcript,
        json!({"previous_summary":"横幅は 80 mm","turns":[["次は縦幅","了解"]]})
    );
    let req = requests.try_recv()?;
    assert_eq!(req["input"][3]["content"], "縦は 60 mm");
    assert!(
        req["input"][2]["content"]
            .as_str()
            .unwrap()
            .contains("見出しは青")
    );
    assert_eq!(run(&app, 2, 10, "chat context", &[]).await?, before);
    run(&app, 2, 10, "chat ask", &[("message", "完成")]).await?;
    requests.try_recv()?;
    requests.try_recv()?;
    run(&app, 2, 10, "chat ask", &[("reset", "true")]).await?;
    let cleared = run(&app, 2, 10, "chat context", &[]).await?;
    assert!(!cleared.contains("80 mm") && !cleared.contains("見出しは青"));
    assert!(
        run(&app, 2, 10, "chat profile", &[])
            .await?
            .contains("敬語")
    );
    run(&app, 2, 11, "chat profile", &[("clear", "true")]).await?;
    assert!(
        !run(&app, 2, 10, "chat profile", &[])
            .await?
            .contains("敬語")
    );
    assert!(requests.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn optional_tools_use_the_provider_and_preserve_the_response_type() -> Result<()> {
    use axum::routing::get;
    let tmp = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let (tx, mut calls) = mpsc::unbounded_channel();
    let server=Router::new()
        .route("/v1/operations",get(|| async {Json(json!({
            "official.typst.render":{"description":"image","media":"image/png","filename":"document.png"},
            "official.typst.pdf":{"description":"pdf","media":"application/pdf","filename":"document.pdf"}
        }))}))
        .route("/v1/call/official.typst.render",post(move |headers:HeaderMap,Json(input):Json<Value>| {
            let tx=tx.clone();
            async move {
                tx.send((headers["x-nelfie-plugin"].clone(),input)).unwrap();
                use base64::Engine;
                let png = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap();
                ([("content-type","image/png")],png)
            }
        }))
        .route("/v1/responses",post(|Json(body):Json<Value>| async move {
            let input=body["input"].as_array().unwrap();
            assert_eq!(body["model"], "gpt-6-luna");
            let last=input.last().unwrap();
            let text=|value:&str|Json(json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":value}]}]}));
            if body.get("tools").is_none(){return text("no tools");}
            let call=|tool:&str,id:&str,args:Value|{
                let selected=body["tools"].as_array().unwrap().iter().find(|t| t["name"].as_str().unwrap().ends_with(tool)).unwrap();
                if tool=="typst_document_1_render" {
                    assert_eq!(selected["parameters"]["required"],json!(["source"]));
                    assert_eq!(selected["parameters"]["properties"]["format"]["enum"],json!(["png","pdf"]));
                }
                json!({"type":"function_call","name":selected["name"],"arguments":args.to_string(),"call_id":id})
            };
            let output = if last["type"]=="function_call_output" {
                match last["call_id"].as_str().unwrap() {
                    "forced" => {
                        assert!(body.get("tool_choice").is_none());
                        return text("only dice");
                    }
                    "bad-time" => {
                        for item in &input[input.len()-3..] {
                            let error:Value=serde_json::from_str(item["output"].as_str().unwrap()).unwrap();
                            assert!(error["error"].is_string());
                        }
                        return text("invalid arguments");
                    }
                    "now" => {
                        let many=&input[input.len()-3];
                        assert_eq!(many["call_id"],"many");
                        let result:Value=serde_json::from_str(many["output"].as_str().unwrap()).unwrap();
                        let rolls=result["rolls"].as_array().unwrap();
                        assert_eq!(rolls.len(),3);
                        let sum:u64=rolls.iter().map(|n| n.as_u64().unwrap()).sum();
                        assert_eq!(result["total"],sum);
                        let dice=&input[input.len()-2];
                        assert_eq!(dice["call_id"],"roll");
                        let roll=dice["output"].as_str().unwrap().parse::<u8>().unwrap();
                        assert!((1..=6).contains(&roll));
                        let times:Value=serde_json::from_str(last["output"].as_str().unwrap()).unwrap();
                        assert!(times["Asia/Tokyo"].as_str().unwrap().ends_with("+09:00"));
                        assert!(times["UTC"].as_str().unwrap().ends_with("+00:00"));
                        vec![
                            json!({"type":"reasoning","encrypted_content":"x".repeat(12000)}),
                            call("typst_document_1_render","first",json!({"source":"$x^2$","format":"png"})),
                            call("typst_document_1_render","second",json!({"source":format!("Rolled {roll}")}))
                        ]
                    }
                    "second" => {
                        let reasoning = input.iter().find(|item| item["type"] == "reasoning").unwrap();
                        assert_eq!(reasoning["encrypted_content"].as_str().unwrap().len(),12000);
                        assert!(reasoning.get("content").is_none());
                        for result in &input[input.len()-2..] {
                            assert_eq!(result["output"][1]["type"],"input_image");
                            assert!(result["output"][1]["image_url"].as_str().unwrap().starts_with("data:image/png;base64,iVBOR"));
                        }
                        vec![call("typst_document_1_render","corrected",json!({"source":"$x^3$"}))]
                    }
                    "corrected" => {
                        assert_eq!(last["output"][1]["type"],"input_image");
                        return text("修正した図です");
                    }
                    _ => panic!("unexpected continuation")
                }
            } else {
                match last["content"].as_str().unwrap() {
                    "truncated" => return Json(json!({
                        "status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
                        "output":[call("typst_document_1_render","partial",json!({"source":"do not run"}))],
                        "error":{"message":"sensitive upstream error"}
                    })),
                    "force" => {
                        assert_eq!(body["tools"].as_array().unwrap().len(),1);
                        assert_eq!(body["tool_choice"], "required");
                        vec![call("dice_random_1_roll","forced",json!({}))]
                    }
                    "invalid" => vec![
                        call("dice_random_1_roll-many","bad-count",json!({"count":101,"sides":6})),
                        call("typst_document_1_render","bad-source",json!({"source":42})),
                        call("time-tool_time_1_current-time","bad-time",json!({"timezones":"Asia/Tokyo"}))
                    ],
                    "chain" => vec![
                        call("dice_random_1_roll-many","many",json!({"count":3,"sides":6})),
                        call("dice_random_1_roll","roll",json!({"sides":6})),
                        call("time-tool_time_1_current-time","now",json!({"timezones":["Asia/Tokyo","UTC"]}))
                    ],
                    "edit" => {
                        assert_eq!(input.len(),4);
                        assert_eq!(input[2]["content"][1]["type"], "input_image");
                        assert!(input[2]["content"][1]["image_url"].as_str().unwrap().starts_with("data:image/png;base64,"));
                        assert_eq!(input[1]["role"],"assistant");
                        let source=input[1]["content"].as_str().unwrap();
                        assert!(source.contains("typst/document@1.render"));
                        assert!(source.contains("$x^3$") && !source.contains("Rolled ") && source.contains("修正した図です"));
                        assert!(!source.contains("function_call") && !source.contains("test-image"));
                        return text("editable");
                    }
                    _ => panic!("tools unexpectedly available")
                }
            };
            Json(json!({"status":"completed","output":output}))
        }));
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let (mut app, grants) = official(
        tmp.path(),
        &base,
        &["openai-provider", "chat", "typst", "dice", "time-tool"],
    )
    .await?;
    Arc::get_mut(&mut app.0).unwrap().responses.endpoint =
        format!("{base}/v1/responses").parse()?;
    let change = |id, update| app.change(42, &app.view(42)?.revision, id, update);
    assert_eq!(
        run(&app, 2, 10, "chat ask", &[("message", "picture")]).await?,
        "no tools"
    );
    assert!(
        change(
            "chat",
            Change::Apis([("typst/document@1.render".into(), "wrong".into())].into())
        )
        .is_err()
    );
    change("chat", Change::Apis(grants))?;
    assert_eq!(
        run(
            &app,
            3,
            10,
            "chat ask",
            &[("message", "force"), ("tool", "dice/random@1.roll")]
        )
        .await?,
        "only dice"
    );
    assert_eq!(
        run(
            &app,
            2,
            10,
            "chat ask",
            &[("message", "picture"), ("tool", "off")]
        )
        .await?,
        "no tools"
    );
    assert_eq!(
        run(&app, 2, 10, "chat ask", &[("message", "invalid")]).await?,
        "invalid arguments"
    );
    assert!(calls.is_empty());
    run(&app, 1, 10, "chat enable", &[]).await?;
    let Err(error) = app.mention(42, 10, 1, "truncated".into(), pending()).await else {
        panic!("incomplete generation must fail")
    };
    let message = error.downcast::<crate::services::UserError>()?.0;
    assert!(message.contains("出力上限") && !message.contains("sensitive"));
    assert!(calls.is_empty());
    let (tx, mut progress) = mpsc::channel(4);
    let turn = crate::app::Turn {
        progress: Some(tx),
        .."chain".into()
    };
    let display = turn.display.clone();
    let Some(Reply::Attachments(files)) = app.mention(42, 10, 1, turn, pending()).await? else {
        panic!()
    };
    assert!(progress.try_recv()?.contains("実行"));
    assert!(progress.try_recv()?.contains("作成"));
    assert!(progress.try_recv()?.contains("画像を確認"));
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].caption.as_deref(), Some("修正した図です"));
    let Some(crate::runtime::Presentation::Subtext(footer)) = display.get() else {
        panic!()
    };
    assert!(footer.starts_with("model: gpt-6-luna time: ") && footer.ends_with(" ms"));
    assert!(files[0].bytes.starts_with(b"\x89PNG"));
    assert!(!String::from_utf8(app.0.storage.read(42)?.unwrap())?.contains("iVBOR"));
    let (provider, input) = calls.try_recv()?;
    assert_eq!(provider, "typst");
    assert_eq!(input, json!({"source":"$x^2$"}));
    let (provider, input) = calls.try_recv()?;
    assert_eq!(provider, "typst");
    assert!(input["source"].as_str().unwrap().starts_with("Rolled "));
    assert_eq!(calls.try_recv()?.1, json!({"source":"$x^3$"}));
    assert!(
        matches!(app.mention(42,10,2,"edit".into(),pending()).await?,
        Some(Reply::Text(text)) if text=="editable")
    );
    change("time-tool", Change::Disable)?;
    change("typst", Change::Disable)?;
    change("dice", Change::Remove)?;
    assert_eq!(
        run(&app, 2, 10, "chat ask", &[("message", "picture")]).await?,
        "no tools"
    );
    let chat = app
        .view(42)?
        .plugins
        .into_iter()
        .find(|p| p.listing.manifest.id == "chat")
        .unwrap();
    assert!(
        chat.enabled
            && chat.available_apis.is_empty()
            && !chat.api_grants.contains_key("dice/random@1.roll")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn chat_reads_only_approved_history_in_the_invoking_channel() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/responses", listener.local_addr()?);
    // Only the model is simulated. The second request exposes the exact tool
    // output that would cross the network.
    let (tx, mut outputs) = mpsc::unbounded_channel();
    let server = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                let last = body["input"].as_array().unwrap().last().unwrap();
                let reply = |text| {
                    Json(json!({"status":"completed","output":[{"type":"message",
                "role":"assistant","content":[{"type":"output_text","text":text}]}]}))
                };
                if last["type"] == "function_call_output" {
                    tx.send(
                        serde_json::from_str::<Value>(last["output"].as_str().unwrap()).unwrap(),
                    )
                    .unwrap();
                    return reply("checked");
                }
                let Some(tools) = body["tools"].as_array() else {
                    return reply("no tools");
                };
                assert_eq!(tools.len(), 1);
                let name = tools[0]["name"].as_str().unwrap();
                let args = match last["content"].as_str().unwrap() {
                    "other channel" => json!({"channel":10}),
                    "author" => json!({"author_id":"123456789012345678"}),
                    "older" => json!({"page":2}),
                    _ => json!({}),
                };
                Json(
                    json!({"status":"completed","output":[{"type":"function_call",
                "name":name,"arguments":args.to_string(),"call_id":"list"}]}),
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let mut app = App::open(tmp.path().into(), &[42], false, Default::default())?;
    Arc::get_mut(&mut app.0).unwrap().responses.endpoint = endpoint.parse()?;
    app.set_message_content(true);
    install_chat(&app)?;
    let change = |id, update| app.change(42, &app.view(42)?.revision, id, update);
    let mut grants = Values::new();
    for id in ["kaibun", "senryu"] {
        let zip = artifact(id)?;
        grants.insert(format!("{id}/history@1.list"), crate::package::digest(&zip));
        install(&app, &zip, Values::new())?;
        change(id, Change::Enable)?;
        let source = app
            .discord_commands(42)
            .into_iter()
            .find(|(c, _)| c.name == id)
            .unwrap()
            .1;
        app.run(
            42,
            command(1, 10, &source),
            &format!("{id} enable"),
            Values::new(),
        )
        .await?;
    }
    for (author, text) in [
        (123456789012345678, "「しんぶんし」だよ"),
        (2, "寝る前に動画をひとつもう朝だ"),
    ]
    .into_iter()
    .chain([(2, "トマト"); 5])
    {
        for watch in app.watchers(42, 10)? {
            app.watch_reply(watch, author, text.into()).await?;
        }
    }
    let ask = |user, channel, text: &'static str| {
        let app = &app;
        async move { run(app, user, channel, "chat ask", &[("message", text)]).await }
    };
    assert_eq!(ask(2, 10, "recent").await?, "no tools");
    let palindrome = "kaibun/history@1.list";
    change(
        "chat",
        Change::Apis([(palindrome.to_owned(), grants.remove(palindrome).unwrap())].into()),
    )?;
    assert_eq!(ask(2, 10, "author").await?, "checked");
    let result = outputs.try_recv()?;
    assert_eq!(
        result["entries"],
        json!([{"author_id":"123456789012345678","text":"しんぶんし"}])
    );
    ask(2, 10, "older").await?;
    let older = outputs.try_recv()?;
    assert_eq!(older["total"], 6);
    assert_eq!(older["entries"], result["entries"]);
    ask(3, 11, "recent").await?;
    assert_eq!(outputs.try_recv()?["entries"], json!([]));
    ask(3, 11, "other channel").await?;
    assert!(outputs.try_recv()?["error"].is_string());
    change("chat", Change::Apis(grants))?;
    run(&app, 1, 10, "chat enable", &[]).await?;
    app.mention(42, 10, 3, "recent".into(), pending()).await?;
    assert_eq!(
        outputs.try_recv()?["entries"],
        json!([{"author_id":"2","text":"寝る前に\n動画をひとつ\nもう朝だ"}])
    );
    Ok(())
}
