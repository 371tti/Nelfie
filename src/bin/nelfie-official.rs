use clap::Parser;
use std::net::SocketAddr;

#[derive(Parser)]
#[command(version, about = "Nelfie 公式 API ゲートウェイ")]
struct Gateway {
    #[command(flatten)]
    file: nelfie::settings::ConfigFile,
    #[arg(long)]
    addr: Option<SocketAddr>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Gateway::parse();
    let Some(mut settings) = args.file.load::<nelfie::official::Settings>(
        "config/official.toml",
        include_str!("../../config/official.example.toml"),
    )?
    else {
        return Ok(());
    };
    if let Some(addr) = args.addr {
        settings.addr = addr;
    }
    nelfie::official::serve(settings).await
}
