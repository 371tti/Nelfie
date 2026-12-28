use ratex_layout::{LayoutOptions, layout, to_display_list, validate_layout};
use ratex_render::{RenderOptions, render_to_png};
use ratex_types::color::Color;

const FONT_SIZE: f64 = 48.0;
const PADDING: usize = 20;

pub fn render(source: &str, pdf: bool) -> Result<Vec<u8>, String> {
    if pdf {
        return Err("TeX only supports PNG output".into());
    }

    let source = source.trim();
    let expression = [("$$", "$$"), ("$", "$"), (r"\(", r"\)"), (r"\[", r"\]")]
        .into_iter()
        .find_map(|(start, end)| source.strip_prefix(start)?.strip_suffix(end))
        .unwrap_or(source)
        .trim();
    if expression.is_empty() || expression.contains('$') {
        return Err("Expected one math expression".into());
    }

    let ast = ratex_parser::parse(expression).map_err(|err| err.to_string())?;
    let formula = layout(&ast, &LayoutOptions::default());
    validate_layout(&formula)?;
    let width = formula.width * FONT_SIZE;
    let height = (formula.height + formula.depth) * FONT_SIZE;
    if !(0.0 < width && width <= 4096.0 && 0.0 < height && height <= 2048.0) {
        return Err("Invalid formula dimensions".into());
    }

    let options = RenderOptions {
        font_size: FONT_SIZE as f32,
        padding: PADDING as f32,
        background_color: Color::new(0.0, 0.0, 0.0, 0.0),
        ..RenderOptions::default()
    };
    let png = render_to_png(&to_display_list(&formula), &options)?;
    format_formula(&png).map_err(|err| err.to_string())
}

// RaTeX exposes the raster only as RGBA PNG. Use its alpha channel to keep
// the foreground monochrome and put the margin around visible ink.
fn format_formula(png: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut reader = png::Decoder::new(png).read_info()?;
    let (width, height) = reader.info().size();
    let (width, height) = (width as usize, height as usize);
    let mut mask = Vec::with_capacity(width * height);
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    while let Some(row) = reader.next_row()? {
        let y = mask.len() / width;
        for (x, &[_, _, _, alpha]) in row.data().as_chunks::<4>().0.iter().enumerate() {
            if alpha > 0 {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
            mask.push(((u16::from(alpha) * 0xcc + 127) / 255) as u8);
        }
    }
    if left == width {
        return Err("Empty formula".into());
    }

    let w = right - left + 2 * PADDING;
    let h = bottom - top + 2 * PADDING;
    let mut image = vec![0; w * h];
    for y in top..bottom {
        let start = (y - top + PADDING) * w + PADDING;
        image[start..start + right - left]
            .copy_from_slice(&mask[y * width + left..y * width + right]);
    }

    let mut output = Vec::new();
    let encoder = png::Encoder::new(&mut output, w as u32, h as u32);
    encoder.write_header()?.write_image_data(&image)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimiters_do_not_change_the_formula() {
        let expected = render(r"\frac{a}{b}", false).unwrap();
        for source in [
            r"$\frac{a}{b}$",
            r" $$ \frac{a}{b} $$ ",
            r"\(\frac{a}{b}\)",
            r"\[\frac{a}{b}\]",
        ] {
            assert_eq!(render(source, false).unwrap(), expected);
        }
    }

    #[test]
    fn integral_has_monochrome_ink_and_a_tight_black_margin() {
        let png = render(r"\int_0^1 x^2\,dx", false).unwrap();
        let mut reader = png::Decoder::new(&png[..]).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(info.color_type, png::ColorType::Grayscale);
        assert_eq!(pixels.iter().max(), Some(&0xcc));

        let width = info.width as usize;
        let rows = pixels.chunks_exact(width);
        let visible = |row: &[u8]| row.iter().any(|&pixel| pixel > 0);
        assert_eq!(rows.clone().position(visible), Some(20));
        assert_eq!(rows.rev().position(visible), Some(20));
        let columns = (0..width).map(|x| pixels[x..].iter().step_by(width).any(|&p| p > 0));
        assert_eq!(columns.clone().position(|ink| ink), Some(20));
        assert_eq!(columns.rev().position(|ink| ink), Some(20));
    }

    #[test]
    fn rejects_invalid_empty_or_oversize_formulas() {
        for source in [
            "$a$ $b$",
            r"\input{Cargo.toml}",
            r"\frac{a}",
            r"\phantom{x}",
            r"x\hspace{100em}",
            r"\rule{1em}{50em}",
        ] {
            assert!(render(source, false).is_err(), "{source}");
        }
    }
}
