// The renderer resolves SVG references inside this document. A single strip keeps
// six distinct portraits, their filter and quote.json within the 12-file limit.
pub(super) fn strip(icon: &str, speakers: usize) -> Result<Option<String>, String> {
    if speakers == 0 {
        return Ok(None);
    }
    let filter = match icon {
        "通常" | "モノクロ" => return Ok(None),
        "セピア" => gradient("0.10 0.39 0.68 0.90 1", "0.05 0.26 0.51 0.77 0.97", "0.03 0.15 0.32 0.57 0.84"),
        "青写真" => gradient("0.01 0.03 0.10 0.38 0.93", "0.05 0.17 0.40 0.71 0.99", "0.16 0.36 0.62 0.84 1"),
        "夕焼け" => gradient("0.12 0.44 0.84 1 1", "0.03 0.10 0.22 0.53 0.95", "0.21 0.36 0.33 0.27 0.69"),
        "ネオン" => gradient("0.03 0.23 0.98 0.15 0.8", "0.01 0.05 0.13 0.84 1", "0.13 0.61 0.84 0.99 1"),
        "白黒2階調" => format!("{LUMA}{}", transfer("discrete", ["0 0 1"; 3])),
        "ポスター" => transfer("discrete", ["0 0.24 0.52 0.8 1"; 3]),
        "ネガ" => transfer("table", ["1 0"; 3]),
        // Fixed seed so that editing the text does not reshuffle the grain.
        // Clip the result to the original alpha, including antialiased edges.
        "ノイズ" => r#"<feTurbulence type="fractalNoise" baseFrequency=".53" numOctaves="3" seed="17"/>
            <feColorMatrix values="1 0 0 0 0  1 0 0 0 0  1 0 0 0 0  0 0 0 0 1" result="grain"/>
            <feComposite in="SourceGraphic" in2="grain" operator="arithmetic" k2="1" k3=".95" k4="-.475"/>
            <feComposite in2="SourceAlpha" operator="in"/>"#.into(),
        _ => return Err("アイコンの加工方法が不正です。".into()),
    };
    let portraits = (0..speakers)
        .map(|i| {
            format!(
                r#"<image x="{}" width="512" height="512" href="portrait-{i}.png"/>"#,
                i * 512
            )
        })
        .collect::<String>();
    Ok(Some(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="512">
        <filter id="style" x="0%" y="0%" width="100%" height="100%" color-interpolation-filters="sRGB">{filter}</filter>
        <g filter="url(#style)">{portraits}</g></svg>"#,
        speakers * 512
    )))
}

const LUMA: &str = r#"<feColorMatrix type="saturate" values="0"/>"#;

// Sample the same five brightness stops for each channel, leaving alpha intact.
fn gradient(red: &str, green: &str, blue: &str) -> String {
    format!("{LUMA}{}", transfer("table", [red, green, blue]))
}

fn transfer(kind: &str, [r, g, b]: [&str; 3]) -> String {
    format!(
        r#"<feComponentTransfer>
        <feFuncR type="{kind}" tableValues="{r}"/>
        <feFuncG type="{kind}" tableValues="{g}"/>
        <feFuncB type="{kind}" tableValues="{b}"/>
    </feComponentTransfer>"#
    )
}
