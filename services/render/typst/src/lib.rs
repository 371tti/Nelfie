use typst_as_lib::TypstEngine;
use typst_render::RenderOptions;

const PNG_DEFAULTS: &str = r#"#set page(width: auto, height: auto, margin: 8pt, fill: white)
#set text(lang: "ja", font: ("Libertinus Serif", "Noto Serif CJK JP"))
"#;

pub fn render(doc: &render_server::Document, pdf: bool) -> Result<Vec<u8>, String> {
    let source = doc.source.as_str();
    let source = if pdf {
        source.to_owned()
    } else {
        format!("{PNG_DEFAULTS}{source}")
    };
    // Workers resolve exactly this document plus versioned @preview imports.
    let packages = typst_as_lib::package_resolver::PackageResolver::builder()
        .with_in_memory_cache()
        .request_retry_count(1)
        .build();
    let includes = doc
        .files
        .iter()
        .filter(|a| a.path.ends_with(".typ"))
        .map(|a| {
            (
                a.path.as_str(),
                std::str::from_utf8(&a.data).expect("validated source"),
            )
        });
    let engine = TypstEngine::builder()
        .main_file(("main.typ", source))
        .with_static_source_file_resolver(includes)
        .with_static_file_resolver(doc.files.iter().map(|a| (a.path.as_str(), a.data.clone())))
        .add_file_resolver(packages)
        .search_fonts_with(Default::default())
        .build();
    let document = engine.compile().output.map_err(|err| err.to_string())?;

    if pdf {
        return typst_pdf::pdf(&document, &Default::default())
            .map_err(|errors| errors[0].message.to_string());
    }

    let [page] = document.pages() else {
        return Err("multiple-pages".into());
    };
    let options = RenderOptions {
        pixel_per_pt: (216.0 / 72.0).into(),
        ..Default::default()
    };
    typst_render::render(page, &options)
        .encode_png()
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    fn render(source: &str, pdf: bool) -> Result<Vec<u8>, String> {
        super::render(
            &render_server::Document {
                source: source.into(),
                files: vec![],
            },
            pdf,
        )
    }

    #[test]
    fn png_fits_content_with_eight_point_margins_at_216_ppi() {
        let png = render("#rect(width: 20pt, height: 10pt)", false).unwrap();
        assert_eq!(&png[16..20], &108_u32.to_be_bytes());
        assert_eq!(&png[20..24], &78_u32.to_be_bytes());
    }

    #[test]
    fn multiple_pages_require_pdf() {
        let source = "1ページ目 #pagebreak() 2ページ目";
        assert_eq!(render(source, false).unwrap_err(), "multiple-pages");
        assert!(render(source, true).unwrap().starts_with(b"%PDF-"));
    }

    #[test]
    fn local_files_and_private_namespaces_are_unavailable() {
        for source in [
            r#"#read("Cargo.toml")"#,
            r#"#import "@local/cetz:0.3.0": *"#,
        ] {
            assert!(render(source, false).is_err());
        }
    }
}
