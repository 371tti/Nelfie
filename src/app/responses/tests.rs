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

#[test]
fn normalize_tool_schema_preserves_values_and_fields_named_properties() {
    let mut schema = json!({
        "type":"object","properties":{
            "properties":{"type":"array","items":{"type":"string","properties":null},"properties":null},
            "data":{"type":"object","default":{"properties":null},"properties":{}}
        }
    });
    super::normalize_parameters(&mut schema);
    assert_eq!(
        schema["properties"]["properties"],
        json!({"type":"array","items":{"type":"string"}})
    );
    assert_eq!(
        schema["properties"]["data"],
        json!({"type":"object","default":{"properties":null},"properties":{}})
    );
}

fn install(app: &App, zip: &[u8], providers: Values) -> Result<()> {
    let pkg = app.inspect(zip)?;
    if pkg.manifest.id == "chat" {
        for cmd in &pkg.manifest.commands {
            match cmd.name.as_str() {
                "chat memory" | "chat profile" | "chat ask" => assert!(cmd.private_reply()),
                "chat enable" => assert!(!cmd.private_reply()),
                _ => {}
            }
        }
    }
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
    let revision = app
        .discord_commands(42)
        .into_iter()
        .find(|(c, _)| c.name == name.split(' ').next().unwrap())
        .unwrap()
        .1;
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
                assert!(body.get("max_output_tokens").is_none());
                let last = body["input"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                tx.send(body).unwrap();
                if last == "wait" {
                    gate.notified().await;
                }
                if last == "fail" {
                    return Err((StatusCode::UNAUTHORIZED, [("retry-after", "0")], "sensitive upstream error"));
                }
                if last == "limited" {
                    return Err((StatusCode::TOO_MANY_REQUESTS, [("retry-after", "12")], "sensitive upstream error"));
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
        [("openai-provider/text@4".into(), "openai-provider".into())].into(),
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
            [("message".into(), "秘密の会話42".into())].into(),
            Some(turn),
        )
        .await?;
    assert!(matches!(answer,Reply::Text(t) if t=="応答 秘密の会話42"));
    assert!(
        matches!(display.get(),Some(crate::runtime::Presentation::Subtext(text)) if text.starts_with("model: second time: "))
    );
    let req = requests.try_recv()?;
    assert!(
        req["instructions"]
            .as_str()
            .unwrap()
            .starts_with("custom\n")
    );
    assert!(
        req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["type"] == "web_search")
    );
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
            assert_eq!(req["input"][1]["content"], "応答 秘密の会話42");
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
        assert!(!req.to_string().contains("秘密の会話42"));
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
            .any(|f| f.name == "Shared History" && f.value == "0 件")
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
    // Long messages and replies must fit Discord without prematurely evicting recent history.
    let long = "あ".repeat(2000);
    for n in 0..7 {
        let reply = run(&app, 4, 10, "chat ask", &[("message", &long)]).await?;
        assert_eq!(reply.encode_utf16().count(), 2000);
        assert!(reply.ends_with('…'));
        let input = requests.try_recv()?;
        assert_eq!(input["input"].as_array().unwrap().len(), 1 + 2 * n);
    }
    let error = run(&app, 4, 10, "chat ask", &[("message", "limited")])
        .await
        .unwrap_err()
        .downcast::<crate::services::UserError>()?
        .0;
    assert!(error.contains("OpenAI") && error.contains("12 秒後") && !error.contains("sensitive"));
    requests.try_recv()?;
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
    assert!(
        req["instructions"]
            .as_str()
            .unwrap()
            .starts_with("custom\n")
    );
    assert!(
        req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["type"] == "web_search")
    );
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
    assert!(status.contains("1 件") && !status.contains("個人の前提"));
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
        [("openai-provider/text@4".into(), "openai-provider".into())].into(),
    )?;
    change(
        "chat",
        Change::Settings(
            [
                ("history_turns".into(), "2".into()),
                ("auto_compact".into(), "false".into()),
            ]
            .into(),
        ),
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
                assert_eq!(body["tools"],json!([{"type":"web_search"}]));
                if last["call_id"] == "fail" { return Err(StatusCode::BAD_REQUEST); }
                if last["call_id"] == "wait" { gate.notified().await; }
            } else if let Some(tool) = body["tools"].as_array().and_then(|tools| tools.iter().find(|t|t["type"]=="function")) {
                assert!(tool["name"].as_str().unwrap().ends_with("_remember_user"));
                let text = last["content"].as_str().unwrap();
                let quote = if text == "badが好き" { "発言していない" } else { text };
                let id = text.strip_suffix("が好き").unwrap_or(text);
                let answer = if matches!(id, "wait"|"fail") { "" } else { "一度で返答" };
                let updates = json!({"answer":answer,"updates":[
                    {"field":"likes","quote":text,"value":format!("好み {text}")},
                    {"field":"speech","quote":quote,"value":"短文で語尾は「ね」"},
                    {"field":"response","quote":text,"value":"詳しい解説"}
                ]});
                return Ok(Json(json!({"status":"completed","output":[{
                    "type":"function_call","name":tool["name"],"call_id":id,"arguments":updates.to_string()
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
    for args in [vec![], vec![("shared", "true")]] {
        assert!(
            run(&app, 2, 10, "chat memory", &args)
                .await?
                .contains("オン")
        );
    }
    assert_eq!(
        run(&app, 2, 10, "chat ask", &[("message", "図が好きだね")]).await?,
        "一度で返答"
    );
    let first = requests.try_recv()?;
    assert!(
        first["tools"][0]["name"]
            .as_str()
            .unwrap()
            .ends_with("_remember_user")
    );
    assert!(!first["instructions"].as_str().unwrap().contains("Typst"));
    assert!(
        requests.try_recv().is_err(),
        "memory update repeated the inference"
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
    assert!(!req.to_string().contains("図が好き"));
    assert_eq!(req["tools"], json!([{"type":"web_search"}]));
    app.mention(42, 10, 2, "写真が好き".into(), pending())
        .await?;
    assert!(!requests.try_recv()?.to_string().contains("図が好き"));
    assert!(requests.try_recv().is_err());
    let public = run(&app, 2, 10, "chat memory", &[("shared", "true")]).await?;
    assert!(public.contains("写真") && !public.contains("図が好き"));
    assert_eq!(run(&app, 2, 10, "chat memory", &[]).await?, memory);
    run(&app, 2, 10, "chat memory", &[("forget", "speech")]).await?;
    let remaining = run(&app, 2, 10, "chat memory", &[]).await?;
    assert!(!remaining.contains("語尾") && remaining.contains("詳しい解説"));

    // Reject a complete patch when even one quote is absent. Failed or stale
    // generations must not commit previously staged writes either.
    run(&app, 3, 10, "chat memory", &[("enabled", "true")]).await?;
    run(&app, 3, 10, "chat ask", &[("message", "badが好き")]).await?;
    requests.try_recv()?;
    let bad = requests.try_recv()?;
    assert!(
        bad["input"].as_array().unwrap().last().unwrap()["output"]
            .as_str()
            .unwrap()
            .contains("error")
    );
    assert!(
        run(&app, 3, 10, "chat ask", &[("message", "failが好き")])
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
    let task = tokio::spawn(async move {
        run(&busy, 3, 10, "chat ask", &[("message", "waitが好き")]).await
    });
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
            .contains("1 件")
    );
    // Disabling an empty scope used to remove the whole preferences record.
    drop(app);
    let app = open()?;
    assert!(run(&app, 3, 10, "chat memory", &[]).await?.contains("オフ"));
    assert!(
        run(&app, 3, 10, "chat memory", &[("shared", "true")])
            .await?
            .contains("オン")
    );
    run(&app, 3, 11, "chat ask", &[("message", "図が好きだね")]).await?;
    assert_eq!(
        requests.try_recv()?["tools"],
        json!([{"type":"web_search"}])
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
                let summary = body["tools"][0]["name"] == "t0_record_summary";
                let fail = body["input"].as_array().unwrap().last().unwrap()["content"] == "fail";
                tx.send(body).unwrap();
                if fail {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                if summary {
                    return Ok(Json(summary_response(json!([1]))));
                }
                let text = "了解";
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
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.last().unwrap()["content"], message);
        assert!(
            input[input.len() - 2]["content"]
                .as_str()
                .unwrap()
                .contains("簡潔な敬語で")
        );
        assert!(
            body["input"][0]["content"]
                .as_str()
                .unwrap()
                .contains("見出しは青")
        );
    }
    run(&app, 2, 10, "chat compact", &[]).await?;
    let request = requests.try_recv()?;
    assert_eq!(request["tools"].as_array().unwrap().len(), 1);
    assert_eq!(request["tools"][0]["name"], "t0_record_summary");
    let transcript: Value = serde_json::from_str(request["input"][0]["content"].as_str().unwrap())?;
    assert_eq!(
        transcript,
        json!([{"number":1,"user":"横幅を 80 mm に","assistant":"了解"}])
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
    assert_eq!(req["input"][2]["content"], "次は縦幅");
    assert_eq!(req["input"][3]["content"], "了解");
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
        json!([{"number":1,"user":"次は縦幅","assistant":"了解"}])
    );
    let req = requests.try_recv()?;
    assert_eq!(req["input"][2]["content"], "縦は 60 mm");
    assert!(
        req["input"][1]["content"]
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
        .route("/v1/call/official.typst.render",post(move |headers:HeaderMap,data:axum::body::Bytes| {
            let tx=tx.clone();
            async move {
                assert_eq!(headers["content-type"],nelfie_document::MIME);
                let doc=nelfie_document::Document::decode(&data).unwrap();
                if doc.source=="$x^3$" {
                    assert_eq!(doc.files[0].path,"draft.png");
                    assert!(doc.files[0].data.starts_with(b"\x89PNG"));
                }
                tx.send((headers["x-nelfie-plugin"].clone(),json!({"source":doc.source}))).unwrap();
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
            if !body["tools"].as_array().is_some_and(|tools| tools.iter().any(|t|t["type"]=="function")) {return text("no tools");}
            let call=|tool:&str,id:&str,args:Value|{
                let selected=body["tools"].as_array().unwrap().iter().find(|t| t["name"].as_str().is_some_and(|id| id.ends_with(tool))).unwrap();
                if tool=="typst_document_2_render" {
                    assert_eq!(selected["parameters"]["required"],json!(["source"]));
                    assert_eq!(selected["parameters"]["properties"]["format"]["enum"],json!(["png","pdf"]));
                }
                json!({"type":"function_call","name":selected["name"],"arguments":args.to_string(),"call_id":id})
            };
            let output = if last["type"]=="function_call_output" {
                match last["call_id"].as_str().unwrap() {
                    "receipt" => {
                        assert_eq!(last["output"][1]["type"],"input_image");
                        return Json(json!({"status":"completed","output":[{"type":"reasoning","summary":[]}]}));
                    }
                    "rolled-after-memory" => {
                        assert!(!body["tools"].to_string().contains("remember_user"));
                        assert!(last["output"].as_str().unwrap().parse::<u32>().is_ok());
                        return text("出目を確認");
                    }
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
                            call("typst_document_2_render","first",json!({"source":"$x^2$","format":"png"})),
                            call("typst_document_2_render","second",json!({"source":format!("Rolled {roll}")}))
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
                        vec![call("typst_document_2_render","corrected",json!({"source":"$x^3$","files":[{"file":"image1","path":"draft.png"}]}))]
                    }
                    "corrected" => {
                        assert_eq!(last["output"][1]["type"],"input_image");
                        return text("修正した図です");
                    }
                    _ => panic!("unexpected continuation")
                }
            } else {
                match last["content"].as_str().unwrap() {
                    "猫が好き。サイコロも振って" => vec![
                        call("remember_user","memory",json!({
                            "answer":"未確認の出目",
                            "updates":[{"field":"likes","quote":"猫が好き","value":"猫派"}]
                        })),
                        call("dice_random_1_roll","rolled-after-memory",json!({"sides":6}))
                    ],
                    "silent-png" => vec![call("typst_document_2_render","receipt",json!({"source":"Hello"}))],
                    "silent-text" => return text("  "),
                    "plain" => return text("hello"),
                    "truncated" => return Json(json!({
                        "status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
                        "output":[call("typst_document_2_render","partial",json!({"source":"do not run"}))],
                        "error":{"message":"sensitive upstream error"}
                    })),
                    "force" => {
                        assert_eq!(body["tools"].as_array().unwrap().len(),1);
                        assert_eq!(body["tool_choice"], "required");
                        vec![call("dice_random_1_roll","forced",json!({}))]
                    }
                    "invalid" => vec![
                        call("dice_random_1_roll-many","bad-count",json!({"count":101,"sides":6})),
                        call("typst_document_2_render","bad-source",json!({"source":42})),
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
                        assert!(source.contains("typst/document@2.render"));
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
            Change::Apis([("typst/document@2.render".into(), "wrong".into())].into())
        )
        .is_err()
    );
    let mut grants = grants;
    grants.retain(|op, _| !op.starts_with("chat/") && !op.starts_with("openai-provider/"));
    change("chat", Change::Apis(grants))?;
    assert_eq!(
        run(
            &app,
            9,
            10,
            "chat ask",
            &[("message", "猫が好き。サイコロも振って")]
        )
        .await?,
        "出目を確認"
    );
    assert!(run(&app, 9, 11, "chat memory", &[]).await?.contains("猫派"));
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
    drop(files);
    assert!(
        matches!(app.mention(42,10,2,"edit".into(),pending()).await?,
        Some(Reply::Text(text)) if text=="editable")
    );

    // Cross both former per-user and guild limits, then render and inspect an image.
    for _ in 0..30 {
        assert!(matches!(
            app.mention(42, 10, 77, "plain".into(), pending()).await?,
            Some(Reply::Text(text)) if text == "hello"
        ));
    }
    let Some(Reply::Attachments(files)) = app
        .mention(42, 10, 77, "silent-png".into(), pending())
        .await?
    else {
        panic!("a completed generation with a valid file needs no text")
    };
    assert_eq!(calls.try_recv()?.1, json!({"source":"Hello"}));
    assert_eq!(files.len(), 1);
    assert!(files[0].bytes.starts_with(b"\x89PNG"));
    assert_eq!(
        files[0].caption.as_deref(),
        Some("生成したファイルを添付しました。")
    );
    drop(files);

    // An earlier turn's attachment must never turn an empty answer into success.
    let before = app.0.storage.read(42)?;
    assert!(matches!(
        app.mention(42, 10, 78, "silent-text".into(), pending()).await?,
        Some(Reply::Text(text)) if text.contains("回答が届きませんでした")
    ));
    assert_eq!(before, app.0.storage.read(42)?);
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
            && chat.available_apis == ["openai-provider/text@3.catalog"]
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
                let mut external = tools
                    .iter()
                    .filter_map(|tool| tool["name"].as_str())
                    .filter(|name| !name.ends_with("_remember_user"));
                let Some(name) = external.next() else {
                    return reply("no tools");
                };
                assert!(
                    external.next().is_none(),
                    "only the approved history API may be exposed"
                );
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

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn official_catalog_can_chain_a_render_into_an_expression() -> Result<()> {
    use axum::routing::get;
    use image::{DynamicImage, ImageFormat};
    let tmp = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = Router::new()
        .route("/v1/operations", get(async || Json(json!({
            "official.typst.render":{"description":"image","media":"image/png","filename":"document.png"},
            "official.typst.pdf":{"description":"pdf","media":"application/pdf","filename":"document.pdf"},
            "official.tex.render":{"description":"image","media":"image/png","filename":"math.png"},
            "official.voice.speakers":{"description":"speakers","media":"application/json"},
            "official.voice.synthesize":{"description":"voice","media":"audio/wav","filename":"voice.wav"}
        }))))
        .route("/v1/call/official.typst.render", post(async || {
            let mut png = std::io::Cursor::new(Vec::new());
            DynamicImage::new_rgb8(16, 8).write_to(&mut png, ImageFormat::Png).unwrap();
            ([("content-type","image/png")], png.into_inner())
        }))
        .route("/v1/responses", post(async |Json(body):Json<Value>| {
            assert!(!body.to_string().contains("nelfie:"));
            assert!(!body.to_string().contains("test-only-secret"));
            let input = body["input"].as_array().unwrap();
            let last = input.last().unwrap();
            if last["call_id"] == "grade" && last["type"] == "function_call_output" {
                let results = &input[input.len()-8..];
                let result = |i:usize| serde_json::from_str::<Value>(results[i]["output"].as_str().unwrap()).unwrap();
                assert_eq!(result(0)["votes"], json!({"tea":1,"coffee":0}));
                assert!(result(0).get("voters").is_none());
                assert_eq!(result(1)["entrants"],0);
                assert!(result(1)["winner_ids"].is_null());
                assert_eq!(result(2)["capacity"],3);
                assert_eq!(result(3),json!({"models":["gpt-6-luna"], "default_model":"gpt-6-luna"}));
                assert!(results[4]["output"].as_str().unwrap().contains("Pong!"));
                assert!(results[5]["output"].as_str().unwrap().contains("そらさん"));
                assert!(results[6]["output"].as_str().unwrap().contains("日本の首都"));
                assert!(results[7]["output"].as_str().unwrap().contains("正解！"));
                return Json(json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"checked"}]}]}));
            }
            let tools = body["tools"].as_array().unwrap();
            let call = |suffix:&str, id:&str, args:Value| {
                let tool = tools.iter().find(|t| t["name"].as_str().is_some_and(|id| id.ends_with(suffix))).unwrap();
                json!({"type":"function_call","call_id":id,"name":tool["name"],"arguments":args.to_string()})
            };
            let output = match last["call_id"].as_str() {
                None if last["content"] == "status" => vec![
                    call("poll_votes_1_results","poll",json!({})),
                    call("giveaway_draw_1_status","giveaway",json!({})),
                    call("attendance_event_1_summary","attendance",json!({})),
                    call("openai-provider_text_3_catalog","catalog",json!({})),
                    call("ping_health_1_check","ping",json!({})),
                    call("hello_greeting_1_greet","hello",json!({"name":"そら"})),
                    call("quiz_questions_1_list","quiz",json!({})),
                    call("quiz_questions_1_answer","grade",json!({"number":1,"text":"東京"})),
                ],
                None => {
                    assert!(tools.len() > 16);
                    vec![call("typst_document_2_render","draw",json!({"source":"Hello"}))]
                }
                Some("draw") => {
                    assert!(last["output"][0]["text"].as_str().unwrap().contains("image1"));
                    assert_eq!(last["output"][1]["type"],"input_image");
                    vec![call("expressions_image_1_prepare","sticker",json!({"kind":"sticker","image":"image1","name":"こんにちは"}))]
                }
                Some("sticker") => {
                    assert_eq!(last["output"][1]["type"], "input_image", "{last}");
                    vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"プレビューです"}]})]
                }
                _ => unreachable!(),
            };
            Json(json!({"status":"completed","output":output}))
        }));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let plugins = [
        "openai-provider",
        "chat",
        "typst",
        "quote",
        "tex",
        "time-tool",
        "voicevox",
        "voice-channel",
        "dice",
        "kaibun",
        "senryu",
        "poll",
        "giveaway",
        "attendance",
        "hello",
        "ping",
        "quiz",
        "expressions",
    ];
    let (mut app, mut grants) = official(tmp.path(), &base, &plugins).await?;
    Arc::get_mut(&mut app.0).unwrap().responses.endpoint =
        format!("{base}/v1/responses").parse()?;
    for id in plugins {
        assert!(
            grants.keys().any(|op| op.starts_with(&format!("{id}/"))),
            "{id} has no API"
        );
    }
    grants.remove("chat/channel@1.model");
    app.change(42, &app.view(42)?.revision, "chat", Change::Apis(grants))?;
    run(&app, 1, 10, "chat enable", &[]).await?;
    let Some(Reply::Attachments(mut files)) =
        app.mention(42, 10, 1, "create".into(), pending()).await?
    else {
        panic!()
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename, "sticker.png");
    let png = image::load_from_memory(&files[0].bytes)?.to_rgba8();
    assert_eq!(png.dimensions(), (320, 320));
    assert_eq!(png[(160, 0)][3], 0);
    assert_eq!(png[(160, 160)][3], 255);
    let button = app
        .expression_controls(42, 10, 1, &mut files)
        .pop()
        .unwrap();
    assert!(button.label.contains("こんにちは"));
    let take = |channel, user| app.take_expression(42, channel, user, &button.custom_id);
    assert!(take(10, 2).is_err());
    assert!(take(11, 1).is_err());
    assert_eq!(take(10, 1).unwrap().1, files[0].bytes);
    assert!(take(10, 1).is_err());
    let tomorrow = chrono::DateTime::<chrono::Utc>::from(
        std::time::SystemTime::now() + std::time::Duration::from_secs(86400),
    )
    .format("%Y-%m-%d %H:%M")
    .to_string();
    for (name, args) in [
        (
            "poll create",
            vec![("question", "Drink?"), ("choices", "tea|coffee")],
        ),
        ("giveaway start", vec![("prize", "tea"), ("minutes", "30")]),
        (
            "attendance create",
            vec![
                ("title", "party"),
                ("start", tomorrow.as_str()),
                ("capacity", "3"),
            ],
        ),
    ] {
        let source = app
            .discord_commands(42)
            .into_iter()
            .find(|(c, _)| name.starts_with(&c.name))
            .unwrap()
            .1;
        let values = args
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let Reply::Embed { buttons, .. } =
            app.run(42, command(1, 10, &source), name, values).await?
        else {
            panic!()
        };
        if name == "poll create" {
            app.interact(
                42,
                crate::app::Actor::Discord(987654321),
                &buttons[0].custom_id,
                None,
            )
            .await?;
        }
    }
    assert_eq!(
        run(&app, 2, 10, "chat ask", &[("message", "status")]).await?,
        "checked"
    );
    Ok(())
}

fn summary_response(sources: Value) -> Value {
    let arguments = json!({"notes":[{"kind":"decision","text":"横幅は 80 mm","sources":sources}]});
    json!({"status":"completed","output":[{"type":"function_call","call_id":"summary",
        "name":"t0_record_summary","arguments":arguments.to_string()}]})
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn hundreds_of_turns_preserve_minutes_and_validate_compaction_sources() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/responses", listener.local_addr()?);
    let (tx, mut requests) = mpsc::unbounded_channel();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            let attempts = attempts.clone();
            async move {
                let summary = body["tools"][0]["name"] == "t0_record_summary";
                tx.send(body).unwrap();
                if summary {
                    let first = attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0;
                    // First try to cite a turn outside the segment being summarized.
                    Json(summary_response(if first {
                        json!([193])
                    } else {
                        json!([1, 192])
                    }))
                } else {
                    Json(
                        json!({"status":"completed","output":[{"type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":"返事"}]}]}),
                    )
                }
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
    app.change(
        42,
        &app.view(42)?.revision,
        "chat",
        Change::Settings(
            [
                ("history_turns".into(), "384".into()),
                ("auto_compact".into(), "true".into()),
            ]
            .into(),
        ),
    )?;
    run(&app, 1, 10, "chat enable", &[]).await?;
    // Seed a real saved channel so we can stress both Wasm boundaries without
    // bypassing the host's per-minute request limits.
    let mut data: Value = serde_json::from_slice(&app.0.storage.read(42)?.unwrap())?;
    let turns: Vec<_> = (1..=383)
        .map(|i| {
            json!([
                format!(
                    "ユーザー はな\nメッセージID {}\n質問{i} {}",
                    1000 + i,
                    "猫".repeat(90)
                ),
                "返事".repeat(50)
            ])
        })
        .collect();
    let info: serde_json::Map<_, _> = (1..=383)
        .map(|i| {
            (
                (i - 1).to_string(),
                json!({"minute":i/2,"message_id":(1000+i).to_string()}),
            )
        })
        .collect();
    let history =
        json!({"provider":data["openai-provider"]["installation"],"turns":turns,"info":info});
    assert!((200_000..320 * 1024).contains(&history.to_string().len()));
    data["chat"]["records"]["channels"]["10"] = json!(json!({"history":history}).to_string());
    app.0.storage.commit(42, &serde_json::to_vec(&data)?)?;
    drop(app);
    let app = open()?;
    let turn = |id: &str, minute: u64| crate::app::Turn {
        text: "続き".into(),
        metadata: json!({"author":{"user":"<@2>","display":"はな"},"message_id":id,
            "channel":"<#10>","guild_id":"42","minute":minute})
        .to_string(),
        ..Default::default()
    };
    app.mention(42, 10, 2, turn("1384", 191), pending()).await?;
    let body = requests.try_recv()?;
    let raw = body["input"].as_array().unwrap();
    assert_eq!(raw[0]["content"], "09:00");
    assert!(raw[1]["content"].as_str().unwrap().contains("質問1 "));
    assert_eq!(raw.len(), 383 * 2 + 192 + 1);
    assert!(
        raw.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("メッセージID 1384")
    );
    let before = app.0.storage.read(42)?;
    assert!(
        app.mention(42, 10, 2, turn("1385", 201), pending())
            .await
            .is_err()
    );
    let summary = requests.try_recv()?;
    let transcript: Value = serde_json::from_str(summary["input"][0]["content"].as_str().unwrap())?;
    assert_eq!(transcript.as_array().unwrap().len(), 192);
    assert_eq!(app.0.storage.read(42)?, before);
    app.mention(42, 10, 2, turn("1385", 201), pending()).await?;
    requests.try_recv()?;
    let body = requests.try_recv()?;
    let input = body["input"].as_array().unwrap();
    let summary = input[0]["content"].as_str().unwrap();
    assert!(summary.contains("decision") && summary.contains(r#""message_ids":["1001","1192"]"#));
    assert_eq!(input[1]["content"], "10:36");
    assert!(input[2]["content"].as_str().unwrap().contains("質問193 "));
    assert_eq!(input[input.len() - 2]["content"], "12:21");
    assert_eq!(input[input.len() - 3]["content"], "返事");
    assert!(
        input.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("はな")
    );
    drop(app);
    let app = open()?;
    app.mention(42, 10, 2, turn("1386", 201), pending()).await?;
    let body = requests.try_recv()?;
    assert_eq!(body["input"][0]["content"], summary);
    assert_eq!(
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["content"] == "12:21")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn ordinary_channel_posts_keep_only_opaque_images_and_do_not_invoke_ai() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/responses", listener.local_addr()?);
    let (tx, mut requests) = mpsc::unbounded_channel();
    let server = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
                Json(
                    json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"返事"}]}]}),
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let open = || -> Result<App> {
        let mut app = App::open(dir.path().into(), &[42], false, Default::default())?;
        Arc::get_mut(&mut app.0).unwrap().responses.endpoint = endpoint.parse()?;
        app.set_message_content(true);
        Ok(app)
    };
    let app = open()?;
    install_chat(&app)?;
    app.change(
        42,
        &app.view(42)?.revision,
        "chat",
        Change::Settings(
            [
                ("history_turns".into(), "384".into()),
                ("guild_note".into(), "共通ルール".into()),
            ]
            .into(),
        ),
    )?;
    run(&app, 1, 10, "chat enable", &[]).await?;
    assert!(app.collects_history(42, 10)?);
    assert!(!app.collects_history(42, 11)?);
    let post = crate::app::Turn {
        passive: true,
        message_id: Some(884),
        text: "公開チャンネルの写真".into(),
        metadata: json!({"author":{"display":"はな"},"message_id":"884","minute":60}).to_string(),
        attachments: serde_json::from_value(json!([{
            "id":"5","filename":"x.png","content_type":"image/png","size":45,
            "url":"https://cdn.discordapp.com/attachments/10/5/x.png?hm=not-stored","proxy_url":""
        }]))?,
        ..Default::default()
    };
    assert!(app.mention(42, 10, 2, post, pending()).await?.is_none());
    assert!(requests.is_empty());
    let saved = app.0.storage.read(42)?.unwrap();
    assert!(!std::str::from_utf8(&saved)?.contains("not-stored"));
    let data: Value = serde_json::from_slice(&saved)?;
    assert_eq!(data["chat"]["records"]["images"]["10"][0]["message"], 884);
    drop(app);
    let app = open()?;
    run(&app, 1, 11, "chat enable", &[]).await?;
    app.mention(42, 11, 2, "別チャンネル".into(), pending())
        .await?;
    run(&app, 2, 10, "chat ask", &[("message", "個人")]).await?;
    for _ in 0..2 {
        let body = requests.try_recv()?.to_string();
        assert!(body.contains("共通ルール") && !body.contains("写真"));
    }
    app.mention(42, 10, 3, "さっきの話".into(), pending())
        .await?;
    let body = requests.try_recv()?;
    assert_eq!(body["input"][1]["content"], "10:00");
    assert!(
        body["input"][2]
            .to_string()
            .contains("公開チャンネルの写真")
    );
    assert_eq!(body["input"][3]["content"], "さっきの話");
    run(&app, 1, 10, "chat clear", &[]).await?;
    let saved: Value = serde_json::from_slice(&app.0.storage.read(42)?.unwrap())?;
    assert!(saved["chat"]["records"]["images"]["10"].is_null());
    run(&app, 1, 10, "chat disable", &[]).await?;
    assert!(!app.collects_history(42, 10)?);
    // A previously cleared optional string was absent from the persisted
    // map. Reload the actual Wasm with that state and run a subscribed mention.
    let mut saved: Value = serde_json::from_slice(&app.0.storage.read(42)?.unwrap())?;
    saved["chat"]["settings"]
        .as_object_mut()
        .unwrap()
        .remove("guild_note");
    app.0.storage.commit(42, &serde_json::to_vec(&saved)?)?;
    drop(app);
    let app = open()?;
    assert!(matches!(
        app.mention(42, 11, 3, "why?".into(), pending()).await?,
        Some(Reply::Text(_))
    ));
    let body = requests.try_recv()?;
    assert!(!body.to_string().contains("共通ルール"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn direct_and_replied_images_reach_the_provider_once_even_after_passive_collection()
-> Result<()> {
    use crate::app::Turn;
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (tx, mut requests) = mpsc::unbounded_channel();
    let expected = "https://cdn.discordapp.com/attachments/10/5/x.png?ex=ffffffff&is=10&hm=abc123";
    let image = json!({
        "id":"5","filename":"x.png","content_type":"image/png","size":9876543,
        "url":expected,"proxy_url":""
    });
    let movie = json!({
        "id":"6","filename":"long.mp4","content_type":"video/mp4","size":9000000,
        "url":"https://cdn.discordapp.com/attachments/10/6/long.mp4","proxy_url":""
    });
    let broken = json!({
        "id":"7","filename":"broken.png","content_type":"image/png","size":8,
        "url":"https://cdn.discordapp.com/attachments/10/7/broken.png?ex=2&is=1&hm=dead","proxy_url":""
    });
    let server = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                tx.send(body).unwrap();
                Json(
                    json!({"status":"completed","output":[{"type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":"返事"}]}]}),
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let mut app = App::open(dir.path().into(), &[42], false, Default::default())?;
    Arc::get_mut(&mut app.0).unwrap().responses.endpoint =
        format!("http://{addr}/v1/responses").parse()?;
    // Any attempt to fetch an image (including HEAD) must stay on loopback
    // and fail this test, even if the application recovers from a failed GET.
    let (attempt, mut outbound) = mpsc::unbounded_channel();
    let proxy = reqwest::Proxy::custom(move |u| {
        if u.scheme() == "https" {
            attempt
                .send(u.host_str().unwrap_or_default().to_owned())
                .unwrap();
            Some(format!("http://{addr}"))
        } else {
            None
        }
    });
    Arc::get_mut(&mut app.0).unwrap().responses.client =
        reqwest::Client::builder().proxy(proxy).build()?;
    app.set_message_content(true);
    install_chat(&app)?;
    run(&app, 1, 10, "chat enable", &[]).await?;
    let original = |passive| -> Result<Turn> {
        Ok(Turn {
            message_id: Some(884),
            text: "この画像は？".into(),
            passive,
            attachments: serde_json::from_value(json!([broken, image, movie]))?,
            ..Default::default()
        })
    };
    app.mention(42, 10, 2, original(true)?, pending()).await?;
    assert!(requests.is_empty());
    let reply = Turn {
        message_id: Some(885),
        reply_id: Some(884),
        text: "この画像は？".into(),
        reply_images: original(false)?.attachments,
        ..Default::default()
    };
    for turn in [reply, original(false)?] {
        let Some(Reply::Text(reply)) = app.mention(42, 10, 2, turn, pending()).await? else {
            panic!("missing answer")
        };
        assert!(
            reply.contains("1 件省略") && reply.contains("返事"),
            "{reply}"
        );
        let request = requests.try_recv()?;
        let input = request["input"].as_array().unwrap();
        let last = &input.last().unwrap()["content"];
        assert_eq!(last[1]["image_url"], expected);
        assert_eq!(request.to_string().matches("hm=abc123").count(), 1);
        assert!(!request.to_string().contains("data:image/"));
        assert!(!request.to_string().contains("hm=dead"));
        let state = app.0.storage.read(42)?.unwrap();
        assert!(!std::str::from_utf8(&state)?.contains("hm=abc123"));
        run(&app, 1, 10, "chat clear", &[]).await?;
    }
    let link = "https://images.example/test.webp?auth=abc%2Bdef&v=1";
    let text = format!("この画像を説明して {link}");
    run(&app, 2, 10, "chat ask", &[("message", &text)]).await?;
    let external = requests.try_recv()?;
    let parts = &external["input"].as_array().unwrap().last().unwrap()["content"];
    assert_eq!(parts[1]["image_url"], link);
    assert_eq!(external.to_string().matches("abc%2Bdef").count(), 1);
    assert!(!std::str::from_utf8(&app.0.storage.read(42)?.unwrap())?.contains("abc%2Bdef"));
    assert!(
        outbound.is_empty(),
        "the host tried to fetch {:?}",
        outbound.try_recv()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn web_search_is_auto_only_and_cites_the_source_in_discord() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1/responses", listener.local_addr()?);
    let server = Router::new().route("/v1/responses", post(|Json(body): Json<Value>| async move {
        let search = body["tools"].as_array().is_some_and(|tools| tools.iter().any(|tool|tool["type"]=="web_search"));
        if search {
            Json(json!({"status":"completed","output":[
                {"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"図書館"}},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"本日は開館。","annotations":[
                    {"type":"url_citation","start_index":0,"end_index":6,"title":"図書館","url":"https://library.example/open"}
                ]}]}]}))
        } else {
            Json(json!({"status":"completed","output":[{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"検索なし"}]}]}))
        }
    }));
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let mut app = App::open(dir.path().into(), &[42], false, Default::default())?;
    Arc::get_mut(&mut app.0).unwrap().responses.endpoint = endpoint.parse()?;
    install_chat(&app)?;
    let question = ("message", "今開いてる？");
    let text = run(&app, 2, 10, "chat ask", &[question]).await?;
    assert_eq!(
        text,
        "本日は開館。 [library.example](<https://library.example/open>)"
    );
    assert_eq!(
        run(&app, 2, 10, "chat ask", &[question, ("tool", "off")]).await?,
        "検索なし"
    );
    app.change(
        42,
        &app.view(42)?.revision,
        "chat",
        Change::Settings([("web_search".into(), "false".into())].into()),
    )?;
    assert_eq!(run(&app, 2, 10, "chat ask", &[question]).await?, "検索なし");
    Ok(())
}

#[cfg(test)]
mod quote {
    use crate::{
        Reply,
        app::{Origin, Turn, testing::official},
    };
    use anyhow::Result;
    use axum::{
        Json, Router,
        body::Bytes,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use std::sync::Arc;

    async fn respond(Json(body): Json<Value>) -> Json<Value> {
        let last = body["input"].as_array().unwrap().last().unwrap();
        let tool = |name: &str, args: Value, key: &str| {
            let t = body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"].as_str().is_some_and(|id| id.ends_with(name)))
                .unwrap();
            json!({"type":"function_call","name":t["name"],"arguments":args.to_string(),"call_id":key})
        };
        let output = match last["call_id"].as_str() {
            None if last.to_string().contains("満杯の履歴") => {
                tool("quote_history_1_list", json!({"keyword":"星"}), "large")
            }
            Some("large") => {
                let page: Value = serde_json::from_str(last["output"].as_str().unwrap()).unwrap();
                assert_eq!(page["total"], 100, "{page}");
                assert_eq!(page["next_offset"], 2);
                assert_eq!(
                    page["entries"][1]["posts"][0]["content"]
                        .as_str()
                        .unwrap()
                        .chars()
                        .count(),
                    800
                );
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"100件あります"}]})
            }
            None if last.to_string().contains("引用履歴") => tool(
                "quote_history_1_list",
                json!({"author_id":"101","keyword":"青空"}),
                "recall",
            ),
            Some("recall") => {
                let page: Value = serde_json::from_str(last["output"].as_str().unwrap()).unwrap();
                assert_eq!(page["total"], 1, "{page}");
                let posts = &page["entries"][0]["posts"];
                assert_eq!(posts[0]["message_id"], "77");
                assert_eq!(posts[1]["author_id"], "101");
                assert_eq!(posts[1]["content"], "青空");
                assert_eq!(posts[2]["message_id"], "79");
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"青空を見つけました"}]})
            }
            None => tool(
                "typst-skill_guide_1_read",
                json!({"topic":"quote"}),
                "guide",
            ),
            Some("guide") => {
                assert!(
                    last["output"]
                        .as_str()
                        .unwrap()
                        .contains("quote/card@5.render")
                );
                tool(
                    "quote_card_5_render",
                    json!({"message_ids":["80"]}),
                    "draft",
                )
            }
            Some("draft") => {
                assert_eq!(last["output"][1]["type"], "input_image", "{last}");
                tool(
                    "quote_card_5_render",
                    json!({"message_ids":["79","77","78"],"layout":"会話","color":"青","icon":"セピア"}),
                    "draw",
                )
            }
            Some("draw") => {
                assert_eq!(last["output"][1]["type"], "input_image", "{last}");
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"会話を引用しました"}]})
            }
            _ => panic!(),
        };
        Json(json!({"status":"completed","output":[output]}))
    }

    #[tokio::test]
    #[ignore = "requires the Rust wasm32-unknown-unknown target"]
    async fn quote_passes_user_text_as_data_and_scopes_the_lookup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let origin = format!("http://{addr}");
        let (send, mut receive) = tokio::sync::mpsc::channel(2);
        let router=Router::new()
          .route("/api/v10/channels/10/messages/{id}",get(async |axum::extract::Path(id):axum::extract::Path<String>| Json(json!({
              "id":id,"guild_id":"42","channel_id":"10","type":0,
              "author":{"id":if id=="78"{"101"}else{"100"},"username":"sora","discriminator":"0","global_name":"そら"},
              "content":if id == "78" { "青空" } else { "#panic(123)\n雨のち晴れ \\[ads\\] \\[定義\\]" },"timestamp":"2026-01-01T00:00:00.000000+00:00","tts":false,
              "mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false
          }))))
          .route("/v1/responses",post(respond))
          .route("/embed/avatars/0.png",get(async || include_bytes!("../../../web/nelfie.png").as_slice()))
          .route("/v1/operations",get(async ||Json(json!({
              "official.typst.render":{"description":"png","media":"image/png","filename":"document.png"},
              "official.typst.pdf":{"description":"pdf","media":"application/pdf","filename":"document.pdf"}
          }))))
          .route("/v1/call/official.typst.render",post(move |bytes:Bytes|{
              let send=send.clone();
              async move {send.send(bytes).await.unwrap();([("content-type","image/png")],include_bytes!("../../../web/nelfie.png").as_slice())}
          }));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut app, mut grants) = official(
            dir.path(),
            &origin,
            &["typst", "quote", "typst-skill", "openai-provider", "chat"],
        )
        .await?;
        Arc::get_mut(&mut app.0).unwrap().responses.endpoint =
            format!("{origin}/v1/responses").parse()?;
        Arc::get_mut(&mut app.0).unwrap().avatar_origin = origin.parse()?;
        let commands = app.discord_commands(42);
        let (menu, source) = commands
            .iter()
            .find(|(cmd, _)| cmd.name == "Quote")
            .unwrap();
        assert_eq!(
            menu.kind,
            twilight_model::application::command::CommandType::Message
        );
        let http = twilight_http::Client::builder()
            .proxy(addr.to_string(), true)
            .ratelimiter(None)
            .build();
        let http = Arc::new(http);
        let turn = Turn {
            http: Some(http.clone()),
            ..Turn::default()
        };
        let origin = Origin::Discord {
            user: 2,
            channel: 10,
            can_manage: false,
            source,
            elapsed: 1,
            attachment_limit: 1 << 20,
        };
        let reply = app
            .run_turn(
                42,
                origin,
                "quote",
                [("message_id".into(), "77".into())].into(),
                Some(turn),
            )
            .await?;
        let Reply::Attachments(files) = reply else {
            panic!()
        };
        assert_eq!(files[0].controls.len(), 5);
        assert_eq!(files[0].controls[4].label, "アイコン　モノクロ");
        assert_eq!(files[0].controls[2].choices.len(), 25);
        let edit = &files[0].controls[0].custom_id;
        assert_eq!(files[0].controls[0].label, "背景　黒");
        assert!(
            app.redraw(42, 10, 3, (edit, None), http.clone(), 1 << 20)
                .await
                .is_err()
        );
        assert!(
            app.redraw(42, 11, 3, (edit, Some("白")), http.clone(), 1 << 20)
                .await
                .is_err()
        );
        let data = receive.try_recv()?;
        let doc = nelfie_document::Document::decode(&data).unwrap();
        assert!(!doc.source.contains("#panic"));
        let get = |name| &doc.files.iter().find(|a| a.path == name).unwrap().data;
        let text: Value = serde_json::from_slice(get("quote.json"))?;
        assert_eq!(
            text["posts"][0]["content"],
            "#panic(123)\n雨のち晴れ [ads] [定義]"
        );
        assert_eq!(text["posts"][0]["display"], "そら");
        assert!(
            !image::load_from_memory(get("portrait-0.png"))?
                .color()
                .has_color()
        );
        let (filename, updated) = app
            .redraw(42, 10, 3, (edit, Some("白")), http.clone(), 1 << 20)
            .await?;
        assert_eq!(filename.filename(), files[0].filename);
        assert_eq!(updated.controls[0].label, "背景　白");
        assert!(
            app.redraw(42, 10, 3, (edit, Some("白")), http.clone(), 1 << 20)
                .await
                .is_err()
        );
        let doc = nelfie_document::Document::decode(&receive.try_recv()?).unwrap();
        let read = |doc: &nelfie_document::Document| {
            serde_json::from_slice::<Value>(
                &doc.files
                    .iter()
                    .find(|f| f.path == "quote.json")
                    .unwrap()
                    .data,
            )
            .unwrap()
        };
        assert_eq!(read(&doc)["style"]["background"], "白");
        let rejected = updated.controls[0].custom_id.clone();
        filename.restore(&app, 42).await?;
        assert!(
            app.redraw(42, 10, 2, (&rejected, Some("黒")), http.clone(), 1 << 20)
                .await
                .is_err()
        );
        drop(updated);
        let select = files[0]
            .controls
            .iter()
            .find(|c| c.choices.iter().any(|s| s == "Klee One"))
            .unwrap();
        assert!(
            app.redraw(
                42,
                10,
                2,
                (&select.custom_id, Some("invalid")),
                http.clone(),
                1 << 20
            )
            .await
            .is_err()
        );
        app.redraw(
            42,
            10,
            2,
            (&select.custom_id, Some("Klee One")),
            http.clone(),
            1 << 20,
        )
        .await?;
        let doc = nelfie_document::Document::decode(&receive.try_recv()?).unwrap();
        assert_eq!(read(&doc)["style"]["font"], "Klee One");
        drop(files);
        let stored = || -> Result<Vec<Value>> {
            Ok(serde_json::from_str(
                app.guild(42)?.plugins["quote"]
                    .saved
                    .records
                    .channel(10)
                    .unwrap(),
            )?)
        };
        let first = stored()?;
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0]["posts"][0],
            json!({
                "message_id":"77","author_id":"100","display":"そら","username":"sora",
                "content":"#panic(123)\n雨のち晴れ [ads] [定義]"
            })
        );
        assert!(first[0]["quoted_at"].as_u64().unwrap() > 0);

        // Chat may use the guide and renderer without permission to read posts
        // separately, or to invoke Typst itself.
        use crate::app::Change;
        grants.retain(|op, _| {
            matches!(
                op.as_str(),
                "quote/card@5.render" | "typst-skill/guide@1.read"
            )
        });
        let history_grant = grants["quote/card@5.render"].clone();
        app.change(
            42,
            &app.view(42)?.revision,
            "chat",
            Change::Apis(grants.clone()),
        )?;
        let commands = app.discord_commands(42);
        let chat = commands.iter().find(|(cmd, _)| cmd.name == "chat").unwrap();
        let origin = Origin::Discord {
            user: 2,
            channel: 10,
            can_manage: true,
            source: &chat.1,
            elapsed: 1,
            attachment_limit: 1 << 20,
        };
        app.run(42, origin, "chat enable", Default::default())
            .await?;
        let turn = Turn {
            http: Some(http.clone()),
            .."会話を引用して".into()
        };
        let Some(Reply::Attachments(images)) =
            app.mention(42, 10, 2, turn, std::future::pending()).await?
        else {
            panic!()
        };
        let doc = nelfie_document::Document::decode(&receive.try_recv()?).unwrap();
        assert_eq!(read(&doc)["style"]["message_ids"], json!(["80"]));
        let doc = nelfie_document::Document::decode(&receive.try_recv()?).unwrap();
        assert_eq!(doc.files.len(), 4);
        let data = read(&doc);
        assert_eq!(data["style"]["icon"], "セピア");
        assert_eq!(data["strip_columns"], 2);
        let strip = doc
            .files
            .iter()
            .find(|f| f.path == "portraits.svg")
            .unwrap();
        let svg = std::str::from_utf8(&strip.data)?;
        assert!(svg.contains("portrait-0.png") && svg.contains("portrait-1.png"));
        assert!(!svg.contains("#panic"));
        let posts = data["posts"].as_array().unwrap();
        assert_eq!(
            posts
                .iter()
                .map(|p| p["speaker"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [0, 1, 0]
        );
        assert_eq!(data["style"]["layout"], "会話");
        assert_eq!(data["style"]["color"], "青");
        assert_eq!(images[0].caption.as_deref(), Some("会話を引用しました"));
        let mut image = images.into_iter().next().unwrap();
        for (user, index, value) in [
            (3, 1, "虹"),
            (4, 3, "通常"),
            (2, 0, "白"),
            (3, 2, "Klee One"),
            (4, 4, "通常"),
            (2, 4, "ノイズ"),
            (4, 3, "文字のみ"),
            (3, 3, "会話"),
        ] {
            let menu = &image.controls[index];
            assert!(menu.custom_id.starts_with("e:quote:"));
            assert!(menu.choices.iter().any(|v| v == value));
            (_, image) = app
                .redraw(
                    42,
                    10,
                    user,
                    (&menu.custom_id, Some(value)),
                    http.clone(),
                    1 << 20,
                )
                .await?;
            let doc = nelfie_document::Document::decode(&receive.try_recv()?).unwrap();
            let data = read(&doc);
            assert_eq!(data["style"]["color"], "虹");
            if value == "文字のみ" {
                assert_eq!(data["style"]["layout"], value);
                assert_eq!(doc.files.len(), 1);
                assert_eq!(image.controls.len(), 4);
                assert_eq!(data["strip_columns"], 0);
            } else {
                assert_eq!(
                    data["style"]["layout"],
                    if index == 1 || value == "会話" {
                        "会話"
                    } else {
                        "通常"
                    }
                );
                assert_eq!(image.controls.len(), 5);
            }
            if index == 4 && value == "通常" {
                assert_eq!(data["strip_columns"], 0);
                assert_eq!(doc.files.len(), 3);
                let png = doc
                    .files
                    .iter()
                    .find(|f| f.path == "portrait-0.png")
                    .unwrap();
                assert_eq!(
                    png.data,
                    include_bytes!("../../../web/nelfie.png").as_slice()
                );
            }
            if value == "会話" {
                assert_eq!(image.controls[4].label, "アイコン　ノイズ");
                assert_eq!(data["strip_columns"], 2);
                assert_eq!(data["style"]["background"], "白");
                assert_eq!(data["style"]["font"], "Klee One");
            }
            if index == 2 {
                assert_eq!(data["style"]["background"], "白");
                assert_eq!(data["style"]["font"], "Klee One");
            }
        }
        // Neither discarded previews nor later redraws are new quotes.
        let quotes = stored()?;
        assert_eq!(quotes.len(), 2);
        assert_eq!(quotes[1], first[0]);
        assert_eq!(quotes[0]["posts"].as_array().unwrap().len(), 3);

        let source = &commands
            .iter()
            .find(|(cmd, _)| cmd.name == "quote-history")
            .unwrap()
            .1;
        let list = |channel| {
            app.run(
                42,
                super::command(2, channel, source),
                "quote-history list",
                Default::default(),
            )
        };
        let Reply::Embed { embed, .. } = list(11).await? else {
            panic!()
        };
        assert!(embed.fields.is_empty());
        let Reply::Embed { embed, .. } = list(10).await? else {
            panic!()
        };
        assert_eq!(embed.fields[1].value, "青空");
        let Reply::Embed { embed, .. } = app
            .run(
                42,
                super::command(2, 10, source),
                "quote-history list",
                [
                    ("author".into(), "101".into()),
                    ("keyword".into(), "晴れ".into()),
                ]
                .into(),
            )
            .await?
        else {
            panic!()
        };
        assert!(
            embed.fields.is_empty(),
            "Both filters must match the same post"
        );

        // A separate grant permits a later turn to search without a Discord HTTP client.
        grants.insert("quote/history@1.list".into(), history_grant);
        app.change(42, &app.view(42)?.revision, "chat", Change::Apis(grants))?;
        let answer = app
            .mention(
                42,
                10,
                2,
                "引用履歴を検索して".into(),
                std::future::pending(),
            )
            .await?;
        assert!(matches!(answer,Some(Reply::Text(text)) if text=="青空を見つけました"));

        let clear = |user| {
            app.run(
                42,
                super::command(user, 10, source),
                "quote-history clear",
                [("confirm".into(), "true".into())].into(),
            )
        };
        assert!(clear(2).await.is_err());
        assert_eq!(stored()?, quotes);
        clear(1).await?;
        assert!(
            app.guild(42)?.plugins["quote"]
                .saved
                .records
                .channel(10)
                .is_none()
        );

        // A full log of long messages must remain searchable under the guest fuel
        // budget. Chat's first page must not cut off the third conversation.
        let mut long = first[0].clone();
        long["posts"][0]["content"] = json!(format!("{}星", "🌟".repeat(799)));
        {
            let mut guild = app.guild(42)?;
            let records = &mut guild.plugins.get_mut("quote").unwrap().saved.records;
            let mut data = serde_json::to_value(&*records)?;
            data["channels"]["10"] = json!(serde_json::to_string(&vec![long; 100])?);
            *records = serde_json::from_value(data)?;
        }
        let answer = app
            .mention(42, 10, 2, "満杯の履歴を検索".into(), std::future::pending())
            .await?;
        assert!(matches!(answer,Some(Reply::Text(text)) if text=="100件あります"));
        Ok(())
    }
}
