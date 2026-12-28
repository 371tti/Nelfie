use super::{Call, Completion, FileInputs, Learner, REMEMBER, fit};
use nelfie_sdk::{
    Api, ApiKind, ApiOutput, Context, SavedReply, bindings::nelfie::plugin::services::File,
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
pub(super) struct ToolResult {
    id: String,
    output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
}

// One batch owns both the live attachments and the data needed to edit them.
// Image labels from earlier batches can still be used as inputs, never as replies.
#[derive(Default)]
struct Draft {
    files: Vec<File>,
    images: Vec<String>,
    sources: Vec<Value>,
}

pub(super) struct Session<'a> {
    inputs: FileInputs,
    learner: Option<Learner<'a>>,
    preference: Option<String>,
    draft: Draft,
    reports: usize,
}

impl<'a> Session<'a> {
    pub(super) fn new(inputs: FileInputs, learner: Option<Learner<'a>>) -> Self {
        Self {
            inputs,
            learner,
            preference: None,
            draft: Draft::default(),
            reports: 0,
        }
    }

    fn progress(&mut self, ctx: &Context, text: &str) -> Result<(), String> {
        if self.reports < 4 {
            ctx.progress(text)?;
            self.reports += 1;
        }
        Ok(())
    }

    pub(super) fn run(
        &mut self,
        ctx: &Context,
        tools: &[Api],
        calls: Vec<Call>,
    ) -> Result<Vec<ToolResult>, String> {
        // Authorize the complete batch before invoking any of its tools.
        let mut rendering = false;
        for call in &calls {
            let tool = tools
                .iter()
                .find(|tool| tool.name == call.name)
                .ok_or("この質問で許可されていないツールが指定されました。")?;
            rendering |= tool.output == ApiKind::File;
        }
        if rendering {
            // Release the preceding draft before asking the host for new file slots.
            self.draft = Draft::default();
            self.progress(ctx, "成果物を作成しています…")?;
        } else if calls.iter().any(|call| call.name != REMEMBER) {
            self.progress(ctx, "ツールを実行しています…")?;
        }

        // Only labels already seen by the model may be used in a parallel batch.
        let args = calls
            .iter()
            .map(|call| self.inputs.resolve(&call.name, &call.arguments))
            .collect::<Vec<_>>();
        let results = calls
            .into_iter()
            .zip(args)
            .map(|(call, args)| self.execute(ctx, call, args))
            .collect::<Result<Vec<_>, _>>()?;
        if rendering && !self.draft.images.is_empty() {
            self.progress(ctx, "生成した画像を確認しています…")?;
        }
        Ok(results)
    }

    fn execute(
        &mut self,
        ctx: &Context,
        call: Call,
        resolved: Result<Option<Value>, String>,
    ) -> Result<ToolResult, String> {
        let Call {
            id,
            name,
            arguments,
        } = call;
        let output = if name == REMEMBER {
            self.remember(arguments).to_string()
        } else {
            // Keep the model's labels in history. Only the invocation receives file handles.
            match resolved.and_then(|args| ctx.call(&name, args.as_ref().unwrap_or(&arguments))) {
                Ok(ApiOutput::Attachment(file)) => {
                    self.draft
                        .sources
                        .push(json!({"name":name,"arguments":arguments}));
                    return self.attach(ctx, id, file);
                }
                Ok(ApiOutput::Json(data)) if data.len() <= 8192 => {
                    serde_json::from_str::<String>(&data).unwrap_or(data)
                }
                Ok(ApiOutput::Json(_)) => {
                    json!({"error":"結果が大きすぎます。範囲を絞ってください。"}).to_string()
                }
                Err(error) => json!({"error":error}).to_string(),
            }
        };
        Ok(ToolResult {
            id,
            output,
            image: None,
        })
    }

    fn remember(&mut self, arguments: Value) -> Value {
        let Some(learner) = self.learner.take() else {
            return json!({"error":"記憶の更新は一度だけです"});
        };
        match learner.apply(arguments) {
            Ok(preference) => {
                self.preference = Some(preference);
                json!({"ok":true})
            }
            Err(reason) => json!({"error":reason}),
        }
    }

    fn attach(&mut self, ctx: &Context, id: String, file: File) -> Result<ToolResult, String> {
        let image = ctx.image_ref(&file)?;
        let output = match (&image, self.inputs.enabled()) {
            (Some(image), true) => {
                format!(
                    "生成画像 {} を確認してください。",
                    self.inputs.add(image, true)
                )
            }
            (Some(_), false) => "生成画像を確認してください。".into(),
            (None, true) => match ctx.file_ref(&file) {
                Ok(reference) => format!(
                    "ファイル {} を作成しました。",
                    self.inputs.add(&reference, false)
                ),
                Err(reason) => format!("作成しましたが、ほかのツールに渡せません。{reason}"),
            },
            (None, false) => "ファイルを作成しました。プレビューはありません。".into(),
        };
        if let Some(image) = &image {
            self.draft.images.push(image.clone());
        }
        self.draft.files.push(file);
        Ok(ToolResult { id, output, image })
    }

    pub(super) fn finish(
        self,
        ctx: &Context,
        text: String,
        after_tools: bool,
    ) -> Result<Completion, String> {
        let Draft {
            files,
            images,
            sources,
        } = self.draft;
        let mut history = match final_text(&text, !files.is_empty(), after_tools) {
            Ok(text) => text,
            Err(reason) => return Ok(Completion::Empty(reason)),
        };
        let reply = if let Some(first) = files.first() {
            ctx.caption(first, &history)?;
            let source = Value::Array(sources).to_string();
            if source.len() <= 12 * 1024 {
                history.push_str("\n添付を生成したときの入力（編集用の参考資料）\n");
                history.push_str(&source);
            }
            SavedReply::Attachments(files)
        } else {
            SavedReply::Text(history.clone())
        };
        // The host accepts a staged preference only with a saved conversation.
        if let Some(preference) = self.preference {
            ctx.stage_preference(&preference)?;
        }
        Ok(Completion::Answer {
            history,
            reply,
            images,
        })
    }
}

fn final_text(text: &str, has_files: bool, after_tools: bool) -> Result<String, &'static str> {
    match text.trim() {
        "" if has_files => Ok("生成したファイルを添付しました。".into()),
        "" if after_tools => Err(
            "ツールの処理後に AI から回答が届きませんでした。操作の結果を確認してから、もう一度お試しください。",
        ),
        "" => Err("AI から回答が届きませんでした。もう一度お試しください。"),
        text => Ok(fit(text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_completion_can_only_caption_an_existing_draft() {
        for blank in ["", " \n　"] {
            assert!(final_text(blank, false, false).is_err());
            assert!(final_text(blank, false, true).is_err());
            assert_eq!(
                final_text(blank, true, true).unwrap(),
                "生成したファイルを添付しました。"
            );
        }
    }
}
