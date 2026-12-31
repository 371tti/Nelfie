//! Identify explicit image links in Discord text without contacting the host.
use regex::Regex;
use reqwest::Url;
use std::sync::LazyLock;

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i:https?://)[^\s<>"`|\\。、，！？「」『』（）【】]+|`+|\|\|"#).unwrap()
});

// Keep balanced parentheses inside filenames and queries. An unmatched close
// ends a Markdown destination even if more prose follows without a space.
fn destination<'a>(token: &'a str, prefix: &str) -> &'a str {
    let (mut parens, mut brackets) = (0, 0);
    for (i, c) in token.char_indices() {
        match c {
            '(' => parens += 1,
            ')' if parens > 0 => parens -= 1,
            '[' => brackets += 1,
            ']' if brackets > 0 => brackets -= 1,
            ')' | ']' => return &token[..i],
            _ => (),
        }
    }
    // Query punctuation may be part of a signature. Only remove matching
    // Markdown delimiters, never round-trip the query through a URL encoder.
    let token = if token.contains('?') {
        token
    } else {
        token.trim_end_matches(['.', ',', '!', ';', ':'])
    };
    for marker in ["***", "**", "__", "~~", "*", "_"] {
        if prefix.ends_with(marker)
            && let Some(link) = token.strip_suffix(marker)
        {
            return link;
        }
    }
    token
}

fn public_image(url: &Url, domain: &str) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && domain.contains('.')
        && ![".localhost", ".local", ".internal", ".lan", ".home.arpa"]
            .iter()
            .any(|suffix| domain.ends_with(suffix))
        && url.path().rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            )
        })
}

pub(crate) fn extract(text: &str, images: &mut Vec<String>) -> String {
    let mut output = String::with_capacity(text.len());
    let mut start = 0;
    let mut ticks = 0;
    let mut spoiler = false;
    for found in TOKENS.find_iter(text) {
        let token = found.as_str();
        if token.starts_with('`') {
            if ticks == 0 {
                ticks = token.len();
            } else if ticks == token.len() {
                ticks = 0;
            }
            continue;
        }
        if token == "||" {
            if ticks == 0 {
                spoiler = !spoiler;
            }
            continue;
        }
        let raw = destination(token, &text[..found.start()]);
        let Ok(url) = Url::parse(raw) else { continue };
        let Some(domain) = url.domain() else { continue };
        let domain = domain.trim_end_matches('.');
        let replacement = if matches!(domain, "cdn.discordapp.com" | "media.discordapp.net")
            && (url.path().starts_with("/attachments/")
                || url.path().starts_with("/ephemeral-attachments/"))
        {
            // Pasted signatures must not enter history, even inside examples.
            raw.split_once('?').map_or(raw, |(base, _)| base)
        } else if ticks == 0 && !spoiler && public_image(&url, domain) {
            // The provider contract requires lowercase https. Keep the original
            // path and query byte-for-byte, including any signed parameters.
            let mut link = raw.to_owned();
            link[..url.scheme().len()].make_ascii_lowercase();
            if images.contains(&link) {
                "[画像]"
            } else if images.len() < 4 {
                images.push(link);
                "[画像]"
            } else {
                "[画像を省略]"
            }
        } else {
            continue;
        };
        output.push_str(&text[start..found.start()]);
        output.push_str(replacement);
        start = found.start() + raw.len();
    }
    output.push_str(&text[start..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_and_duplicates_preserve_the_original_query() {
        let url = "https://img.example/a(1).PNG?sig=a%2Fb+Q&v[]=2!";
        let mut images = Vec::new();
        let body = format!("写真は[ここ]({url})と<{url}>。**HTTPS://img.example/b.webp**！");
        assert_eq!(
            extract(&body, &mut images),
            "写真は[ここ]([画像])と<[画像]>。**[画像]**！"
        );
        assert_eq!(images, [url, "https://img.example/b.webp"]);
        extract(
            "https://x.example/c.jpg https://x.example/d.gif",
            &mut images,
        );
        assert_eq!(
            extract("https://x.example/e.jpeg", &mut images),
            "[画像を省略]"
        );
        assert_eq!(images.len(), 4);
    }

    #[test]
    fn examples_pages_and_private_hosts_stay_text_but_discord_signatures_are_removed() {
        let ordinary = "||https://a.example/a.png|| `https://a.example/b.png`\n```\nhttps://a.example/c.png\n```\nhttps://a.example/page?next=a.jpg http://a.example/d.png https://127.0.0.1/x.png https://user@a.example/y.png";
        let cdn = "https://cdn.discordapp.com/attachments/1/2/file.png";
        let media = "https://media.discordapp.net/ephemeral-attachments/1/3/file.jpeg";
        let mut images = Vec::new();
        let body = format!("{ordinary} `{cdn}?ex=1&is=2&hm=private` {media}?hm=secret。");
        assert_eq!(
            extract(&body, &mut images),
            format!("{ordinary} `{cdn}` {media}。")
        );
        assert!(images.is_empty());
    }
}
