use super::execution::wit::nelfie::api::discord_types::Embed;

pub(crate) fn readable_text(value: &str) -> String {
    let normalized = value
        .trim()
        .lines()
        .map(clamp_heading)
        .collect::<Vec<_>>()
        .join("\n");
    let value = normalized.trim();
    let lines = value.lines().collect::<Vec<_>>();
    if lines.iter().any(|line| {
        let line = line.trim();
        line.starts_with('#') || line.starts_with('>') || line.starts_with("-#")
    }) {
        return value.to_owned();
    }
    if lines.len() > 1 {
        let first = lines[0].trim();
        let rest = lines.iter().skip(1).copied().collect::<Vec<_>>();
        let preserve_list_items = is_list_item(first);
        if preserve_list_items
            && rest
                .iter()
                .all(|line| line.trim().is_empty() || is_list_item(line))
        {
            return value.to_owned();
        }
        return with_details(first, &rest.join("\n"), preserve_list_items);
    }

    if let Some((summary, details)) = sentence_boundary(value) {
        return with_details(summary, details, false);
    }
    value.to_owned()
}

pub(crate) fn readable_embed(embed: &mut Embed) {
    if let Some(description) = &mut embed.description {
        *description = readable_text(description);
    }
    if !embed.fields.is_empty() {
        let fields = std::mem::take(&mut embed.fields);
        let mut counts = std::collections::BTreeMap::new();
        for field in &fields {
            *counts.entry(field.name.as_str()).or_insert(0usize) += 1;
        }
        let items = fields.iter().map(|field| {
            (
                field.name.clone(),
                readable_text(&field.value),
                counts[field.name.as_str()] > 1,
            )
        });
        let description =
            detail_description(embed.description.as_deref().unwrap_or_default(), items);
        if description.chars().count() <= 4_096 {
            embed.description = Some(description);
        } else {
            embed.fields = fields
                .into_iter()
                .map(|mut field| {
                    field.value = readable_text(&field.value);
                    field
                })
                .collect();
        }
    }
}

pub(crate) fn detail_description(
    description: &str,
    items: impl IntoIterator<Item = (String, String, bool)>,
) -> String {
    let mut output = readable_text(description);
    let items = items.into_iter().collect::<Vec<_>>();
    if items.is_empty() {
        return output;
    }
    if !output.trim().is_empty() {
        output.push_str("\n\n");
    }
    output.push_str("### 詳細情報");
    for (title, content, card) in items {
        output.push_str("\n\n");
        if card {
            output.push_str("> ### ");
            output.push_str(title.trim());
            for line in content.lines() {
                output.push_str("\n> ");
                output.push_str(line.trim().strip_prefix("> ").unwrap_or(line.trim()));
            }
        } else {
            output.push_str("**");
            output.push_str(title.trim());
            output.push_str("**");
            if !content.trim().is_empty() {
                output.push('\n');
                output.push_str(&content);
            }
        }
    }
    output
}

fn clamp_heading(line: &str) -> String {
    let trimmed = line.trim_start();
    let indentation = &line[..line.len() - trimmed.len()];
    let (quote, heading) = trimmed
        .strip_prefix("> ")
        .map_or(("", trimmed), |heading| ("> ", heading));
    let level = heading.bytes().take_while(|byte| *byte == b'#').count();
    if (4..=6).contains(&level) && heading[level..].starts_with(' ') {
        format!("{indentation}{quote}###{}", &heading[level..])
    } else {
        line.to_owned()
    }
}

fn with_details(summary: &str, details: &str, preserve_list_items: bool) -> String {
    let details = details
        .lines()
        .map(|line| {
            let line = line.trim();
            if line.is_empty()
                || line.starts_with("-#")
                || line.starts_with('>')
                || line.starts_with('#')
                || (preserve_list_items && is_list_item(line))
            {
                line.to_owned()
            } else {
                format!("-# {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if details.trim().is_empty() {
        summary.trim().to_owned()
    } else {
        format!("{}\n\n{}", summary.trim(), details.trim())
    }
}

fn sentence_boundary(value: &str) -> Option<(&str, &str)> {
    let chars = value.char_indices().collect::<Vec<_>>();
    for (position, (index, character)) in chars.iter().enumerate() {
        let end = index + character.len_utf8();
        let next = chars.get(position + 1).map(|(_, character)| *character);
        let boundary = matches!(*character, '。' | '！' | '？' | '!')
            || (*character == '?' && next.is_none_or(|character| character.is_whitespace()))
            || (*character == '.' && next.is_some_and(|character| character.is_whitespace()));
        if boundary && !value[end..].trim().is_empty() {
            return Some((&value[..end], value[end..].trim_start()));
        }
    }
    None
}

fn is_list_item(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("• ")
        || line.starts_with("- ")
        || line.starts_with("* ")
        || line.split_once(". ").is_some_and(|(number, _)| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}
