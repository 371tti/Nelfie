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

    #[derive(Deserialize)]
    struct Response {
        output: Vec<Value>,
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

    /// このサーバーで利用を許可されたモデルと、1 回の生成の出力トークン上限を確認します。
    #[provide(
        path = "openai-provider/text@3.capabilities",
        discoverable,
        result = r#"{"type":"object","properties":{"models":{"type":"array","items":{"type":"string"}},"max_output_tokens":{"type":"integer"}},"required":["models","max_output_tokens"],"additionalProperties":false}"#
    )]
    fn capabilities(ctx: &Context, _: Value) -> Result<ApiOutput, String> {
        nelfie_sdk::json_output(
            &json!({"models": catalog(ctx)?, "max_output_tokens": output_limit(ctx)?}),
        )
    }

    fn output_limit(ctx: &Context) -> Result<u32, String> {
        ctx.setting("max_output_tokens")?
            .parse()
            .map_err(|_| "出力上限が不正です".into())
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
        if !catalog(ctx)?.contains(&request.model.as_str()) {
            return Err("許可されていないモデルです。".into());
        }
        let limit = output_limit(ctx)?;
        let mut input = Vec::new();
        for message in request.input {
            if matches!(message.role, Role::Assistant) && !message.images.is_empty() {
                return Err("画像は入力メッセージに含めてください。".into());
            }
            input.push(
                json!({"role":message.role,"content":content(message.content,message.images)}),
            );
        }
        let start = input.len();
        let mut body = json!({
            "model": request.model,
            "instructions": request.instructions,
            "input": input,
            "max_output_tokens": limit,
            "store": false
        });
        if request.require_tool {
            if request.tools.is_empty() {
                return Err("利用できるツールがありません。".into());
            }
            body["tool_choice"] = json!("required");
        }
        let mut names = BTreeMap::new();
        if !request.tools.is_empty() {
            // The model's function names have a different alphabet and length limit.
            // Resolve by exact lookup, never by decoding a model-provided ID.
            let mut functions = Vec::new();
            for (index, tool) in request.tools.into_iter().enumerate() {
                let slug: String = tool
                    .name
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
                let name = format!("t{index}_{slug}");
                functions.push(
                    json!({"type":"function","name":name,"description":tool.description,
                    "parameters":tool.parameters,"strict":false}),
                );
                names.insert(name, tool.name);
            }
            body["tools"] = Value::Array(functions);
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        let mut ids = BTreeSet::new();
        if let Some(round) = request.continuation {
            let history = resume(round, &mut ids)?;
            body["input"].as_array_mut().unwrap().extend(history);
        }
        let response: Response = ctx.json("http.openai.responses", &body)?;
        let (calls, text) = parse_output(&response.output, &names, &mut ids)?;
        if !calls.is_empty() {
            // Keep only the tool exchange. Chat supplies the original messages each round.
            let mut history = body["input"].as_array_mut().unwrap().split_off(start);
            history.extend(response.output);
            let mut result = json!({"kind":"tools","calls":calls});
            result["continuation"] = Value::Array(history);
            return Ok(ApiOutput::Json(result.to_string()));
        }
        if text.trim().is_empty() {
            return Err("テキスト応答がありません。".into());
        }
        Ok(ApiOutput::Json(
            json!({"kind":"text","text":text}).to_string(),
        ))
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
                Some("reasoning") if !answering => (),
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
        items: &[Value],
        names: &BTreeMap<String, String>,
        ids: &mut BTreeSet<String>,
    ) -> Result<(Vec<Value>, String), String> {
        let mut calls = Vec::new();
        let mut text = Vec::new();
        for item in items {
            match item["type"].as_str() {
                Some("reasoning") => (),
                Some("message") if item["role"] == "assistant" => {
                    for part in item["content"].as_array().ok_or("応答内容がありません")?
                    {
                        text.push(
                            match part["type"].as_str() {
                                Some("output_text") => part["text"].as_str(),
                                Some("refusal") => part["refusal"].as_str(),
                                _ => None,
                            }
                            .ok_or("応答内容が不正です")?,
                        );
                    }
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
                    let arguments: serde_json::Map<String, Value> =
                        serde_json::from_str(item["arguments"].as_str().ok_or("引数がありません")?)
                            .map_err(|_| "ツールの引数が不正です")?;
                    calls.push(json!({"id":id,"name":name,"arguments":arguments}));
                }
                _ => return Err("生成結果の種類が不正です".into()),
            }
        }
        Ok((calls, text.join("\n")))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn call(id: &str) -> Value {
            json!({"type":"function_call","call_id":id,"name":"t0_roll","arguments":"{}"})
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
        fn rejects_entire_batch_on_invalid_call() {
            let names = BTreeMap::from([("t0_roll".into(), "dice.roll".into())]);
            let mut invalid_args = call("b");
            invalid_args["arguments"] = json!("[]");
            let mut unknown = call("b");
            unknown["name"] = json!("dice.roll");
            for bad in [call("a"), invalid_args, unknown] {
                assert!(parse_output(&[call("a"), bad], &names, &mut BTreeSet::new()).is_err());
            }
        }
    }
}
