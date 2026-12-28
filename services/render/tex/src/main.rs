fn main() -> impl std::process::Termination {
    render_server::run(render_server::Service::Tex, |doc, pdf| {
        nelfie_tex::render(&doc.source, pdf)
    })
}
