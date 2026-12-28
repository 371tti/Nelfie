// Discord returns the original Markdown. Decode punctuation for display only,
// leaving code spans, line breaks and unrelated backslashes intact.
pub(super) fn quote_text(mut input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    while let Some(offset) = input.find(['\\', '`']) {
        out.push_str(&input[..offset]);
        input = &input[offset..];
        if let Some(rest) = input.strip_prefix('\\') {
            if rest.starts_with(['[', ']', '*', '_', '~', '|', '`', '>', '#']) {
                // An escaped backtick must not start a code span.
                out.push_str(&rest[..1]);
                input = &rest[1..];
            } else if let Some(tail) = rest.strip_prefix('\\') {
                out.push_str("\\\\");
                input = tail;
            } else {
                out.push('\\');
                input = rest;
            }
        } else {
            let width = input.bytes().take_while(|&c| c == b'`').count();
            let (ticks, rest) = input.split_at(width);
            out.push_str(ticks);
            if let Some((code, tail)) = rest.split_once(ticks) {
                out.push_str(code);
                out.push_str(ticks);
                input = tail;
            } else {
                input = rest;
            }
        }
    }
    out.push_str(input);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_discord_escapes_from_code_and_literal_paths() {
        assert_eq!(
            quote_text(r"\[ads\] \[定義\] \*文字\* c:\docs\text `\[x\]` ```\[y\]``` \\[z]"),
            r"[ads] [定義] *文字* c:\docs\text `\[x\]` ```\[y\]``` \\[z]"
        );
    }
}
