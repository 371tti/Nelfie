use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const INVALID: &str = "検索結果の出典が不正です";
// Leave room for Chat's attachment notice and model/timing line.
const LIMIT: usize = 1750;

fn source(url: &str) -> Result<String, String> {
    // Page titles may contain arbitrary Discord markup. Display the actual
    // host, and keep URL punctuation out of the Markdown link delimiters.
    let host = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .and_then(|s| s.split(['/', '?', '#']).next())
        .ok_or(INVALID)?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
        || url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "<>\\`".contains(c))
    {
        return Err(INVALID.into());
    }
    let target = url.replace('(', "%28").replace(')', "%29");
    Ok(format!(" [{host}](<{target}>)"))
}

pub(super) fn answer(parts: Vec<&Value>) -> Result<String, String> {
    let mut body = String::new();
    let mut groups = BTreeMap::<usize, Vec<_>>::new();
    let mut seen = BTreeSet::new();
    for (n, part) in parts.into_iter().enumerate() {
        if n > 0 {
            body.push('\n');
        }
        let chunk = match part["type"].as_str() {
            Some("output_text") => part["text"].as_str(),
            Some("refusal") => part["refusal"].as_str(),
            _ => None,
        }
        .ok_or("応答内容が不正です")?;
        let base = body.len();
        body.push_str(chunk);
        let annotations = match &part["annotations"] {
            Value::Null => continue,
            Value::Array(items) if items.is_empty() => continue,
            Value::Array(items) => items,
            _ => return Err(INVALID.into()),
        };
        // Each part uses its own character offsets. Translate them to UTF-8
        // byte indices in the joined text before applying Discord's UTF-16 cap.
        let offsets: Vec<_> = chunk
            .char_indices()
            .map(|(i, _)| base + i)
            .chain([body.len()])
            .collect();
        for item in annotations.iter().filter(|a| a["type"] == "url_citation") {
            let index = |key: &str| {
                item[key]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .and_then(|i| offsets.get(i).copied())
                    .ok_or(INVALID)
            };
            let (start, end) = (index("start_index")?, index("end_index")?);
            let url = item["url"].as_str().ok_or(INVALID)?;
            if start > end {
                return Err(INVALID.into());
            }
            if seen.insert((end, url)) {
                groups.entry(end).or_default().push((start, url));
            }
        }
    }
    if groups.is_empty() {
        return Ok(body);
    }

    let mut result = String::new();
    let mut cursor = 0;
    let mut left = LIMIT - 1;
    for (end, sources) in groups {
        let mut until = end;
        let mut links = String::new();
        for (start, url) in sources {
            let span = &body[start..end];
            // The API may already have supplied a complete ([site](url))
            // citation. Replace just that token, never a cited sentence.
            let token = span
                .strip_prefix('(')
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or(span);
            if start >= cursor
                && token.starts_with('[')
                && token
                    .split_once("](")
                    .is_some_and(|(_, target)| target.strip_suffix(')') == Some(url))
            {
                until = start;
            }
            links.push_str(&source(url)?);
        }
        let count = links.encode_utf16().count();
        if count >= left {
            if result.is_empty() {
                return Err("出典リンクが長すぎます".into());
            }
            result.push('…');
            return Ok(result);
        }
        left -= count;
        for c in body[cursor..until].chars() {
            if c.len_utf16() > left {
                result.push('…');
                result.push_str(&links);
                return Ok(result);
            }
            result.push(c);
            left -= c.len_utf16();
        }
        result.push_str(&links);
        cursor = end;
    }
    for c in body[cursor..].chars() {
        if c.len_utf16() > left {
            result.push('…');
            break;
        }
        result.push(c);
        left -= c.len_utf16();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(part: &Value) -> Result<String, String> {
        answer(vec![part])
    }

    fn cite(start: usize, end: usize, url: &str) -> Value {
        json!({"type":"url_citation","start_index":start,"end_index":end,
            "title":"@everyone ](https://spoof.example/)","url":url})
    }

    #[test]
    fn citations_follow_japanese_claims_and_do_not_duplicate_existing_links() {
        let body = "🐈晴れ。次は雨。([元記事](https://c.example/))";
        let a = cite(1, 4, "https://a.example/(x)");
        let b = cite(1, 4, "https://b.example/");
        let c = cite(8, body.chars().count(), "https://c.example/");
        let output =
            text(&json!({"type":"output_text","text":body,"annotations":[c,a,b,a]})).unwrap();
        assert_eq!(
            output,
            "🐈晴れ。 [a.example](<https://a.example/%28x%29>) [b.example](<https://b.example/>)次は雨。 [c.example](<https://c.example/>)"
        );
    }

    #[test]
    fn separate_parts_have_local_offsets_and_one_shared_limit() {
        let refusal = json!({"type":"refusal","refusal":"非公開分は不明。"});
        let a = json!({"type":"output_text","text":"🐈公開分。","annotations":[cite(1,5,"https://a.example")]});
        let b = json!({"type":"output_text","text":"公開".repeat(865),"annotations":[cite(0,1730,"https://b.example")]});
        let output = answer(vec![&refusal, &a, &b]).unwrap();
        assert!(
            output
                .starts_with("非公開分は不明。\n🐈公開分。 [a.example](<https://a.example>)\n公開")
        );
        assert!(output.ends_with("… [b.example](<https://b.example>)"));
        assert!(output.encode_utf16().count() <= LIMIT);
    }

    #[test]
    fn never_emit_broken_links_or_truncate_uncited_text() {
        let body = "🦀".repeat(1000);
        assert_eq!(
            text(&json!({"type":"output_text","text":body,"annotations":[]})).unwrap(),
            body
        );
        let output =
            text(&json!({"type":"output_text","text":body,"annotations":[cite(0,1000,"https://a.example")]})).unwrap();
        assert!(output.encode_utf16().count() <= LIMIT);
        assert!(output.ends_with("… [a.example](<https://a.example>)"));
        for bad in [
            cite(0, 1001, "https://a.example"),
            cite(1, 0, "https://a.example"),
            cite(0, 1, "https://a.example/>) @everyone"),
            cite(0, 1, "javascript:alert(1)"),
        ] {
            assert!(text(&json!({"type":"output_text","text":body,"annotations":[bad]})).is_err());
        }
    }
}
