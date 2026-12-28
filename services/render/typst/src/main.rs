fn main() -> impl std::process::Termination {
    render_server::run(render_server::Service::Typst, nelfie_typst::render)
}
