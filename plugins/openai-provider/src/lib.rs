mod citations;

#[nelfie_sdk::plugin(fuel = 200_000_000)]
mod api {
    use nelfie_sdk::{Api, ApiOutput, Context};
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet, VecDeque};

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        model: String,
        instructions: String,
        input: Vec<Message>,
        tools: Vec<Api>,
        require_tool: bool,
        #[serde(default)]
        web_search: bool,
        continuation: Option<Continuation>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Continuation {
        items: Vec<Value>,
        results: Vec<ToolResult>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ToolResult {
        id: String,
        output: String,
        image: Option<String>,
    }

    #[derive(Serialize)]
    struct Body {
        model: String,
        instructions: String,
        input: Vec<Value>,
        store: bool,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tools: Vec<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_choice: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        include: Option<[&'static str; 1]>,
    }

    #[derive(Deserialize)]
    struct Response {
        output: Vec<Value>,
    }

    #[derive(Serialize)]
    #[serde(tag = "kind", rename_all = "lowercase")]
    enum Generation {
        Text {
            text: String,
        },
        Tools {
            calls: Vec<Call>,
            continuation: Vec<Value>,
        },
    }

    #[derive(Serialize)]
    struct Call {
        id: String,
        name: String,
        arguments: serde_json::Map<String, Value>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Message {
        role: Role,
        content: String,
        #[serde(default)]
        images: Vec<String>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(rename_all = "lowercase")]
    enum Role {
        User,
        Assistant,
    }

    fn content(text: String, images: Vec<String>) -> Value {
        if images.is_empty() {
            return Value::String(text);
        }
        let mut parts = vec![json!({"type":"input_text","text":text})];
        parts.extend(
            images
                .into_iter()
                .map(|image| json!({"type":"input_image","image_url":image})),
        );
        Value::Array(parts)
    }

    fn catalog(ctx: &Context) -> Result<Vec<&str>, String> {
        Ok(ctx.setting("models")?.split(',').map(str::trim).collect())
    }

    /// 利用可能なモデル ID を列挙します。
    #[provide(
        path = "openai-provider/text@3.models",
        result = r#"{"type":"array","items":{"type":"string"}}"#
    )]
    fn models(ctx: &Context, _: Value) -> Result<ApiOutput, String> {
        Ok(ApiOutput::Json(json!(catalog(ctx)?).to_string()))
    }

    /// 利用可能なモデル ID を列挙します。
    #[provide(
        path = "openai-provider/text@4.models",
        result = r#"{"type":"array","items":{"type":"string"}}"#
    )]
    fn current_models(ctx: &Context, input: Value) -> Result<ApiOutput, String> {
        models(ctx, input)
    }

    /// このサーバーで利用できるモデルと、モデル指定がない場合の既定値を確認します。
    #[provide(
        path = "openai-provider/text@3.catalog",
        discoverable,
        result = r#"{"type":"object","properties":{"models":{"type":"array","items":{"type":"string"}},"default_model":{"type":"string"}},"required":["models","default_model"],"additionalProperties":false}"#
    )]
    fn model_catalog(ctx: &Context, _: Value) -> Result<ApiOutput, String> {
        let models = catalog(ctx)?;
        nelfie_sdk::json_output(&json!({"models": models, "default_model": models[0]}))
    }

    /// 会話から返信または次の操作を生成します。
    #[provide(
        path = "openai-provider/text@3.generate",
        parameters = r#"{
            "type":"object","additionalProperties":false,
            "required":["model","instructions","input","tools","require_tool"],
            "properties":{
                "model":{"type":"string"},"instructions":{"type":"string"},"require_tool":{"type":"boolean"},
                "input":{"type":"array","items":{"type":"object","required":["role","content"],
                    "properties":{"role":{"enum":["user","assistant"]},"content":{"type":"string"},"images":{"type":"array","items":{"type":"string","pattern":"^nelfie:[a-f0-9]{32}$"},"maxItems":8}},"additionalProperties":false}},
                "tools":{"type":"array","items":{"type":"object","required":["name","description","parameters","output"],
                    "properties":{"name":{"type":"string"},"description":{"type":"string"},"parameters":{"type":"object"},
                        "output":{"enum":["json","file"]},"result":{}},"additionalProperties":false}},
                "continuation":{"type":"object","required":["items","results"],"additionalProperties":false,
                    "properties":{"items":{"type":"array"},"results":{"type":"array","items":{
                        "type":"object","required":["id","output"],"additionalProperties":false,
                        "properties":{"id":{"type":"string"},"output":{"type":"string"},"image":{"type":"string","pattern":"^nelfie:[a-f0-9]{32}$"}}}}}}
            }
        }"#,
        result = r#"{"type":"object","oneOf":[
            {"properties":{"kind":{"const":"text"},"text":{"type":"string"}},"required":["kind","text"],"additionalProperties":false},
            {"properties":{"kind":{"const":"tools"},"continuation":{"type":"array"},"calls":{"type":"array","minItems":1,
                "items":{"type":"object","required":["id","name","arguments"],"properties":{
                    "id":{"type":"string"},"name":{"type":"string"},"arguments":{"type":"object"}}}}},
                "required":["kind","continuation","calls"],"additionalProperties":false}
        ]}"#,
        uses = "http.openai.responses"
    )]
    fn generate(ctx: &Context, request: Request) -> Result<ApiOutput, String> {
        current_generate(ctx, request)
    }

    /// 画像 URL と会話から返信または次の操作を生成します。Web 検索は任意です。
    #[provide(
        path = "openai-provider/text@4.generate",
        parameters = r#"{
            "type":"object","additionalProperties":false,
            "required":["model","instructions","input","tools","require_tool"],
            "properties":{
                "model":{"type":"string"},"instructions":{"type":"string"},"require_tool":{"type":"boolean"},"web_search":{"type":"boolean"},
                "input":{"type":"array","items":{"type":"object","required":["role","content"],
                    "properties":{"role":{"enum":["user","assistant"]},"content":{"type":"string"},"images":{"type":"array","items":{"type":"string","pattern":"^(nelfie:[a-f0-9]{32}|https://[^\\s]+)$"},"maxItems":8}},"additionalProperties":false}},
                "tools":{"type":"array","items":{"type":"object","required":["name","description","parameters","output"],
                    "properties":{"name":{"type":"string"},"description":{"type":"string"},"parameters":{"type":"object"},
                        "output":{"enum":["json","file"]},"result":{}},"additionalProperties":false}},
                "continuation":{"type":"object","required":["items","results"],"additionalProperties":false,
                    "properties":{"items":{"type":"array"},"results":{"type":"array","items":{
                        "type":"object","required":["id","output"],"additionalProperties":false,
                        "properties":{"id":{"type":"string"},"output":{"type":"string"},"image":{"type":"string","pattern":"^(nelfie:[a-f0-9]{32}|https://[^\\s]+)$"}}}}}}
            }
        }"#,
        result = r#"{"type":"object","oneOf":[
            {"properties":{"kind":{"const":"text"},"text":{"type":"string"}},"required":["kind","text"],"additionalProperties":false},
            {"properties":{"kind":{"const":"tools"},"continuation":{"type":"array"},"calls":{"type":"array","minItems":1,
                "items":{"type":"object","required":["id","name","arguments"],"properties":{
                    "id":{"type":"string"},"name":{"type":"string"},"arguments":{"type":"object"}}}}},
                "required":["kind","continuation","calls"],"additionalProperties":false}
        ]}"#,
        uses = "http.openai.responses"
    )]
    fn current_generate(ctx: &Context, request: Request) -> Result<ApiOutput, String> {
        if !catalog(ctx)?.contains(&request.model.as_str()) {
            return Err("許可されていないモデルです。".into());
        }
        if request.require_tool && request.tools.is_empty() {
            return Err("利用できるツールがありません。".into());
        }

        let mut ids = BTreeSet::new();
        let mut input = Vec::with_capacity(request.input.len());
        for message in request.input {
            if matches!(message.role, Role::Assistant) && !message.images.is_empty() {
                return Err("画像は入力メッセージに含めてください。".into());
            }
            input.push(
                json!({"role":message.role,"content":content(message.content,message.images)}),
            );
        }
        let start = input.len();
        if let Some(round) = request.continuation {
            input.extend(resume(round, &mut ids)?);
        }

        let mut names = BTreeMap::new();
        let mut tools = Vec::with_capacity(request.tools.len());
        for (index, tool) in request.tools.into_iter().enumerate() {
            let name = function_name(index, &tool.name);
            tools.push(json!({
                "type":"function", "name":name, "description":tool.description,
                "parameters":tool.parameters, "strict":false
            }));
            names.insert(name, tool.name);
        }
        // Hosted search runs entirely inside the Responses API. It has no
        // function name or plugin call ID, and must not shift local aliases.
        if request.web_search {
            tools.push(json!({"type":"web_search"}));
        }
        let mut body = Body {
            model: request.model,
            instructions: request.instructions,
            input,
            store: false,
            include: (!tools.is_empty()).then_some(["reasoning.encrypted_content"]),
            tool_choice: request.require_tool.then_some("required"),
            tools,
        };
        let response: Response = ctx.json("http.openai.responses", &body)?;
        // Chat supplies the original messages each round. Keep only the tool exchange.
        let history = body.input.split_off(start);
        nelfie_sdk::json_output(&parse_output(response.output, history, &names, &mut ids)?)
    }

    // These aliases only go out to the model. Resolve replies by exact lookup.
    fn function_name(index: usize, operation: &str) -> String {
        let slug: String = operation
            .chars()
            .take(56)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!("t{index}_{slug}")
    }

    const MAX_CALLS: usize = 8;

    fn call_id<'a>(item: &'a Value, ids: &mut BTreeSet<String>) -> Result<&'a str, String> {
        let id = item["call_id"].as_str().ok_or("呼び出し ID がありません")?;
        if id.trim().is_empty() || !ids.insert(id.to_owned()) {
            return Err("呼び出し ID が不正または重複しています".into());
        }
        Ok(id)
    }

    fn resume(mut round: Continuation, ids: &mut BTreeSet<String>) -> Result<Vec<Value>, String> {
        let mut pending = VecDeque::new();
        let mut answering = false;
        for item in &round.items {
            match item["type"].as_str() {
                Some("reasoning" | "web_search_call") if !answering => (),
                Some("message") if !answering && item["role"] == "assistant" => (),
                Some("function_call")
                    if !answering
                        && pending.len() < MAX_CALLS
                        && item["name"].is_string()
                        && item["arguments"].is_string() =>
                {
                    pending.push_back(call_id(item, ids)?);
                }
                Some("function_call_output")
                    if (item["output"].is_string()
                        || item["output"].as_array().is_some_and(|parts| {
                            parts.len() == 2
                                && parts[0]["type"] == "input_text"
                                && parts[0]["text"].is_string()
                                && parts[1]["type"] == "input_image"
                                && parts[1]["image_url"].is_string()
                        }))
                        && pending.front().is_some_and(|id| item["call_id"] == *id) =>
                {
                    pending.pop_front();
                    answering = !pending.is_empty();
                }
                _ => return Err("ツールの継続データが不正です".into()),
            }
        }
        if answering
            || pending.is_empty()
            || !pending
                .into_iter()
                .eq(round.results.iter().map(|r| r.id.as_str()))
        {
            return Err("ツールの呼び出しと結果が一致しません".into());
        }
        round.items.extend(
            round
                .results
                .into_iter()
                .map(|r| json!({"type":"function_call_output","call_id":r.id,"output":content(r.output, r.image.into_iter().collect())})),
        );
        Ok(round.items)
    }

    fn parse_output(
        items: Vec<Value>,
        mut history: Vec<Value>,
        names: &BTreeMap<String, String>,
        ids: &mut BTreeSet<String>,
    ) -> Result<Generation, String> {
        let mut calls = Vec::new();
        let mut parts = Vec::new();
        for item in &items {
            match item["type"].as_str() {
                Some("reasoning" | "web_search_call") => (),
                Some("message") if item["role"] == "assistant" => {
                    parts.extend(item["content"].as_array().ok_or("応答内容がありません")?);
                }
                Some("function_call") => {
                    if calls.len() == MAX_CALLS {
                        return Err("ツールの同時呼び出し上限を超えました".into());
                    }
                    let id = call_id(item, ids)?;
                    let name = item["name"]
                        .as_str()
                        .and_then(|n| names.get(n))
                        .ok_or("未提示のツールです")?;
                    let arguments =
                        serde_json::from_str(item["arguments"].as_str().ok_or("引数がありません")?)
                            .map_err(|_| "ツールの引数が不正です")?;
                    calls.push(Call {
                        id: id.into(),
                        name: name.clone(),
                        arguments,
                    });
                }
                _ => return Err("生成結果の種類が不正です".into()),
            }
        }
        if calls.is_empty() {
            // The host already checked status=completed. After tool use an empty
            // caption is valid. Only the caller knows which files it retained.
            return Ok(Generation::Text {
                text: crate::citations::answer(parts)?,
            });
        }
        history.extend(items);
        Ok(Generation::Tools {
            calls,
            continuation: history,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn call(id: &str) -> Value {
            json!({"type":"function_call","call_id":id,"name":"t0_roll","arguments":"{}"})
        }

        #[test]
        fn hosted_search_is_replayed_without_requesting_a_plugin_result() {
            let search = json!({
                "type":"web_search_call", "id":"ws_1", "status":"completed",
                "action":{"type":"search","queries":["Nelfie"]}
            });
            let names = BTreeMap::from([("t0_roll".into(), "dice.roll".into())]);
            let Generation::Tools {
                calls,
                continuation,
            } = parse_output(
                vec![search.clone(), call("a")],
                vec![],
                &names,
                &mut BTreeSet::new(),
            )
            .unwrap()
            else {
                panic!("expected only the local function to require a result");
            };
            assert_eq!(calls.len(), 1);
            let resumed = resume(
                Continuation {
                    items: continuation,
                    results: vec![ToolResult {
                        id: calls[0].id.clone(),
                        output: "6".into(),
                        image: None,
                    }],
                },
                &mut BTreeSet::new(),
            )
            .unwrap();
            assert_eq!(resumed[0], search);
            assert_eq!(resumed[2]["call_id"], "a");
            let message = json!({"type":"message","role":"assistant","content":[{
                "type":"output_text","text":"結果 6",
                "annotations":[{"type":"url_citation","start_index":0,"end_index":2,
                    "url":"https://example.org/source","title":"source"}]
            }]});
            let Generation::Text { text } =
                parse_output(vec![message], resumed, &names, &mut BTreeSet::new()).unwrap()
            else {
                panic!("expected an annotated answer");
            };
            assert!(text.contains("https://example.org/source") && text.contains('6'));
        }

        #[test]
        fn resume_matches_parallel_calls_and_preserves_prior_rounds() {
            let mut items = vec![
                json!({"type":"reasoning","encrypted_content":"abc"}),
                call("a"),
                call("b"),
            ];
            let result = |id: &str| ToolResult {
                id: id.into(),
                output: format!("result-{id}"),
                image: None,
            };
            let reversed = Continuation {
                items: items.clone(),
                results: vec![result("b"), result("a")],
            };
            assert!(resume(reversed, &mut BTreeSet::new()).is_err());
            items = resume(
                Continuation {
                    items,
                    results: vec![result("a"), result("b")],
                },
                &mut BTreeSet::new(),
            )
            .unwrap();
            items.push(call("c"));
            let history = resume(
                Continuation {
                    items,
                    results: vec![result("c")],
                },
                &mut BTreeSet::new(),
            )
            .unwrap();
            assert_eq!(history[0]["encrypted_content"], "abc");
            assert_eq!(history[3]["output"], "result-a");
            assert_eq!(history[4]["output"], "result-b");
            assert_eq!(history[6]["call_id"], "c");
        }

        #[test]
        fn completed_without_caption_finishes_the_tool_exchange() {
            let mut ids = BTreeSet::new();
            let history = resume(
                Continuation {
                    items: vec![call("render")],
                    results: vec![ToolResult {
                        id: "render".into(),
                        output: "画像".into(),
                        image: Some("nelfie:0123456789abcdef0123456789abcdef".into()),
                    }],
                },
                &mut ids,
            )
            .unwrap();
            for output in [
                vec![],
                vec![json!({"type":"reasoning","encrypted_content":"private"})],
                vec![json!({"type":"message","role":"assistant","content":[]})],
            ] {
                let reply =
                    parse_output(output, history.clone(), &BTreeMap::new(), &mut ids).unwrap();
                assert_eq!(
                    serde_json::to_value(reply).unwrap(),
                    json!({"kind":"text","text":""})
                );
            }
            let bad =
                json!({"type":"message","role":"assistant","content":[{"type":"output_text"}]});
            assert!(parse_output(vec![bad], history, &BTreeMap::new(), &mut ids).is_err());
        }

        #[test]
        fn rejects_entire_batch_on_invalid_call() {
            let names = BTreeMap::from([("t0_roll".into(), "dice.roll".into())]);
            let mut invalid_args = call("b");
            invalid_args["arguments"] = json!("[]");
            let mut unknown = call("b");
            unknown["name"] = json!("dice.roll");
            for bad in [call("a"), invalid_args, unknown] {
                assert!(
                    parse_output(vec![call("a"), bad], vec![], &names, &mut BTreeSet::new())
                        .is_err()
                );
            }
        }
    }
}
