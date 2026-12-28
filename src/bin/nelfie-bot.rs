use anyhow::{Context, Result, ensure};
use clap::Parser;
use nelfie::settings::ConfigFile;
use nelfie::{App, auth::Auth, discord, registry::RegistryClient, web};
use serde::Deserialize;
use std::{env, net::SocketAddr, path::PathBuf};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum DiscordMode {
    Off,
    Test,
    Live,
}

#[derive(Deserialize)]
enum Guilds {
    #[serde(rename = "all")]
    All,
    #[serde(untagged)]
    Selected(Vec<u64>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    addr: SocketAddr,
    web_dir: PathBuf,
    data: PathBuf,
    guilds: Guilds,
    admin_ids: Vec<u64>,
    registry: Option<String>,
    allow_local: bool,
    max_permission_level: u8,
    #[serde(default)]
    resources: nelfie::resources::Limits,
    official_api: Option<String>,
    approvals: Option<PathBuf>,
    discord: DiscordMode,
    voice: bool,
}

#[derive(Parser)]
#[command(version, about = "Nelfie Bot Server と Web UI")]
struct Bot {
    #[command(flatten)]
    file: ConfigFile,
    /// 管理画面の静的ファイル
    #[arg(long)]
    web_dir: Option<PathBuf>,
    #[arg(long)]
    addr: Option<SocketAddr>,
    #[arg(long)]
    data: Option<PathBuf>,
    #[arg(long, value_delimiter = ',')]
    guild: Option<Vec<u64>>,
    #[arg(long)]
    registry: Option<String>,
    /// セルフホストで ZIP の直接導入を許可
    #[arg(long)]
    allow_local: bool,
    /// Bot が受け入れるプラグインの権限上限（0〜3）
    #[arg(long)]
    max_permission_level: Option<u8>,
    /// 公式運用専用。公式 API の接続先
    #[arg(long)]
    official_api: Option<String>,
    /// 公式レジストリの審査結果を保存するキャッシュのパス
    #[arg(long)]
    approvals: Option<PathBuf>,
    /// 実際の Discord に接続し、グローバルと対象 Guild のコマンドを一括同期
    #[arg(long)]
    discord: bool,
    /// グローバルと対象 Guild のコマンドを一括同期。テスト応答は本人にのみ表示し、Ctrl+C で解除
    #[arg(long, conflicts_with = "discord")]
    discord_test: bool,
    /// VC と呼び出し元チャンネルの読み上げを有効化（Message Content Intent が必要）
    #[arg(long)]
    voice: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Bot::parse();
    let Some(settings) = args.file.load::<Settings>(
        "config/bot.toml",
        include_str!("../../config/bot.example.toml"),
    )?
    else {
        return Ok(());
    };
    let addr = args.addr.unwrap_or(settings.addr);
    let web_dir = args.web_dir.unwrap_or(settings.web_dir);
    let data = args.data.unwrap_or(settings.data);
    let guilds = args.guild.map(Guilds::Selected).unwrap_or(settings.guilds);
    let allow_local = args.allow_local || settings.allow_local;
    let max_permission_level = args
        .max_permission_level
        .unwrap_or(settings.max_permission_level);
    let registry = args.registry.or(settings.registry);
    let official_api = args.official_api.or(settings.official_api);
    let approvals = args.approvals.or(settings.approvals);
    let voice = args.voice || settings.voice;
    let discord = if args.discord_test {
        DiscordMode::Test
    } else if args.discord {
        DiscordMode::Live
    } else {
        settings.discord
    };
    let discord_test = matches!(discord, DiscordMode::Test);
    let connected = !matches!(discord, DiscordMode::Off);
    ensure!(
        settings.admin_ids.iter().all(|id| *id != 0),
        "admin_ids に無効な ID があります"
    );
    ensure!(
        official_api.is_some() || approvals.is_none(),
        "approvals には official_api が必要です"
    );
    ensure!(
        official_api.is_none() || (registry.is_some() && !allow_local),
        "公式ホストでは registry の指定と allow_local の無効化が必要です"
    );
    ensure!(
        web_dir.join("index.html").is_file(),
        "Web UI がありません: {} (--web-dir で指定できます)",
        web_dir.display()
    );
    ensure!(
        !voice || connected,
        "--voice には --discord または --discord-test が必要です"
    );
    let token = connected
        .then(|| env::var("DISCORD_BOT_TOKEN"))
        .transpose()
        .context("DISCORD_BOT_TOKEN を指定してください")?;
    let registry = registry
        .as_deref()
        .map(RegistryClient::for_bot)
        .transpose()?;
    let official = if let Some(url) = official_api {
        let path = approvals.unwrap_or_else(|| data.join("approvals.json"));
        let api = nelfie::services::Services::connect(
            &url,
            env::var("NELFIE_OFFICIAL_TOKEN").context("公式 API の資格情報が必要です")?,
        )
        .await?;
        let registry = registry.as_ref().unwrap();
        let host = nelfie::policy::OfficialHost::new(api, &path)?;
        match registry.list("nelfie").await {
            Ok(offers) => {
                std::fs::create_dir_all(path.parent().unwrap())?;
                host.sync_reviews(&registry.origin(), &offers)?;
            }
            Err(error) if path.is_file() && error.downcast_ref::<reqwest::Error>().is_some() => {
                eprintln!("レジストリに接続できないため、直近の審査結果で起動します。{error}")
            }
            Err(error) => return Err(error.context("公式レジストリの審査結果を検証できません")),
        }
        Some(host)
    } else {
        None
    };
    let host = nelfie::policy::HostPolicy {
        official,
        max_level: max_permission_level,
        resources: settings.resources,
    };
    let app = match guilds {
        Guilds::All => {
            ensure!(
                matches!(discord, DiscordMode::Live),
                "全 Guild の自動管理には discord = \"live\" が必要です"
            );
            App::open_all(data, host)?
        }
        Guilds::Selected(ids) => App::open(data, &ids, connected, host)?,
    };
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    let connection = token.map(|token| {
        let client = std::sync::Arc::new(twilight_http::Client::new(token.clone()));
        (token, client)
    });
    let auth = Auth::new(
        addr,
        app.clone(),
        allow_local,
        settings.admin_ids,
        connection.as_ref().map(|(_, client)| client.as_ref()),
    )
    .await?;
    let web_origin = auth.web_origin();
    let routes = web::router(app.clone(), auth, registry, allow_local, &web_dir);
    eprintln!("Nelfie Bot Server  {addr}");
    let web = async {
        axum::serve(listener, routes).await?;
        Result::<()>::Ok(())
    };
    if let Some((token, client)) = connection {
        tokio::select! {result=web=>result?,result=discord::run(app,token,client,discord_test,voice,web_origin)=>result?}
    } else {
        web.await?;
    }
    Ok(())
}
