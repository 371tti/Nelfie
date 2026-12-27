use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use nelfie::{
    App,
    auth::Auth,
    author,
    config::Values,
    discord, official,
    package::{self, Package},
    registry::{self, RegistryClient},
    runtime::Runtime,
    web,
};
use std::{
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(version, about = "Nelfie のプラグイン開発とサーバー管理")]
struct Cli {
    #[command(subcommand)]
    operation: Operation,
}
#[derive(Subcommand)]
enum Operation {
    /// Rust プラグインのひな形を作成
    New { path: PathBuf },
    /// Cargo プロジェクトをビルドし、dist に配布用 ZIP を作成
    Build {
        #[arg(default_value = ".")]
        project: PathBuf,
    },
    /// Discord に接続せず、手元のコマンドを1回実行
    Run {
        command: String,
        /// name:そら のように指定
        arguments: Vec<String>,
        #[arg(long, default_value = ".", conflicts_with = "package")]
        project: PathBuf,
        #[arg(long)]
        package: Option<PathBuf>,
        /// 通常設定を key:value で上書き
        #[arg(long = "set")]
        settings: Vec<String>,
        /// /ping などのテスト用に初回応答時間を指定
        #[arg(long)]
        initial_response_ms: Option<u64>,
    },
    /// ZIP を検証しコマンド、権限レベル、設定定義を表示
    Inspect { package: PathBuf },
    /// 配布用 ZIP を指定したパッケージレジストリに公開
    Publish {
        package: PathBuf,
        #[arg(long)]
        registry: String,
        /// ソースの公開先 https://github.com/所有者/リポジトリ
        #[arg(long)]
        github: String,
        /// 公開用の説明。省略するとパッケージの説明を使います
        #[arg(long)]
        description: Option<String>,
    },
    /// パッケージレジストリを起動
    Registry {
        #[arg(long, default_value = "127.0.0.1:8081")]
        addr: SocketAddr,
        #[arg(long, default_value = "data/registry")]
        data: PathBuf,
    },
    /// 公式 API ゲートウェイを起動
    Official {
        #[arg(long, default_value = "127.0.0.1:8082")]
        addr: SocketAddr,
    },
    /// Web UI と Bot Server を起動
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: SocketAddr,
        #[arg(long, default_value = "data/bot")]
        data: PathBuf,
        #[arg(long, required = true, value_delimiter = ',')]
        guild: Vec<u64>,
        #[arg(long)]
        registry: Option<String>,
        /// セルフホストで ZIP の直接導入を許可
        #[arg(long)]
        allow_local: bool,
        /// Bot が受け入れるプラグインの権限上限（0〜3）
        #[arg(long, default_value_t = nelfie::policy::MAX_LEVEL)]
        max_permission_level: u8,
        /// 公式運用専用。公式 API の接続先
        #[arg(long,requires_all=["registry","approvals"],conflicts_with="allow_local")]
        official_api: Option<String>,
        /// 公式審査済みパッケージの JSON ファイル
        #[arg(long, requires = "official_api")]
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
    },
}

fn build(rt: &Runtime, project: &Path) -> Result<Vec<u8>> {
    let wasm = author::build(project)?;
    let config = project.join("config.yaml");
    let yaml = if config.try_exists()? {
        Some(fs::read_to_string(config)?)
    } else {
        None
    };
    package::pack(rt, &wasm, yaml.as_deref())
}

fn pairs(items: Vec<String>) -> Result<Values> {
    let mut out = Values::new();
    for item in items {
        let (key, value) = item
            .split_once(':')
            .context("キーと値は name:そら の形式で指定してください")?;
        ensure!(
            out.insert(key.into(), value.into()).is_none(),
            "キーが重複しています: {key}"
        );
    }
    Ok(out)
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().operation {
        Operation::New { path } => author::new(&path)?,
        Operation::Build { project } => {
            let rt = Runtime::new()?;
            let bytes = build(&rt, &project)?;
            let package = Package::load(&rt, &bytes)?;
            let dir = project.join("dist");
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!(
                "{}-{}.zip",
                package.manifest.id, package.manifest.version
            ));
            fs::write(&path, &bytes)?;
            println!("{}", path.display());
        }
        Operation::Run {
            command,
            arguments,
            project,
            package,
            settings,
            initial_response_ms,
        } => {
            let rt = Runtime::new()?;
            let bytes = match package {
                Some(path) => fs::read(path)?,
                None => build(&rt, &project)?,
            };
            let plugin = Package::load(&rt, &bytes)?;
            let mut arguments = arguments.into_iter().peekable();
            let mut name = command.strip_prefix('/').unwrap_or(&command).to_owned();
            while let Some(part) = arguments.next_if(|s| !s.contains(':')) {
                name.push(' ');
                name.push_str(&part);
            }
            let cmd = plugin
                .manifest
                .commands
                .iter()
                .find(|c| c.name == name)
                .with_context(|| format!("コマンド /{name} がありません"))?;
            let values = plugin
                .schema
                .apply(&plugin.schema.defaults(), pairs(settings)?)?;
            let input = nelfie::runtime::Input {
                args: pairs(arguments.collect())?,
                settings: plugin.schema.guest(&values),
                ms: initial_response_ms,
                ..Default::default()
            };
            let output = rt.invoke(&plugin.component, cmd, input, None).await?;
            let nelfie::runtime::Output::Text(text, buttons) = output else {
                anyhow::bail!("この応答には Discord への接続が必要です")
            };
            for button in buttons {
                println!("ボタン　{}（{} 秒）", button.label, button.ttl_seconds);
            }
            println!("{text}");
        }
        Operation::Inspect { package } => {
            let plugin = Package::load(&Runtime::new()?, &fs::read(package)?)?;
            let mut listing = serde_json::to_value(plugin.listing())?;
            listing["permissions"] =
                serde_json::to_value(nelfie::policy::permissions(&plugin.manifest))?;
            println!("{}", serde_json::to_string_pretty(&listing)?);
        }
        Operation::Publish {
            package,
            registry,
            github,
            description,
        } => {
            let bytes = fs::read(package)?;
            let pkg = Package::load(&Runtime::new()?, &bytes)?;
            RegistryClient::new(&registry)?
                .publish(
                    bytes,
                    Some(
                        &env::var("NELFIE_PUBLISH_TOKEN")
                            .context("NELFIE_PUBLISH_TOKEN を指定してください")?,
                    ),
                    github.trim_end_matches('/'),
                    description.as_deref().unwrap_or(&pkg.manifest.description),
                    None,
                )
                .await?;
            println!(
                "{} {} を公開しました",
                pkg.manifest.id, pkg.manifest.version
            );
        }
        Operation::Registry { addr, data } => registry::serve(addr, data).await?,
        Operation::Official { addr } => official::serve(addr).await?,
        Operation::Serve {
            addr,
            data,
            guild,
            registry,
            allow_local,
            max_permission_level,
            official_api,
            approvals,
            discord,
            discord_test,
            voice,
        } => {
            let connected = discord || discord_test;
            anyhow::ensure!(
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
            let official = if let (Some(url), Some(path)) = (official_api, approvals) {
                let api = nelfie::services::Services::connect(
                    &url,
                    env::var("NELFIE_OFFICIAL_TOKEN").context("公式 API の資格情報が必要です")?,
                )
                .await?;
                Some(nelfie::policy::OfficialHost::new(api, &path)?)
            } else {
                None
            };
            let app = App::open(
                data,
                &guild,
                connected,
                nelfie::policy::HostPolicy {
                    official,
                    max_level: max_permission_level,
                },
            )?;
            let listener = tokio::net::TcpListener::bind(addr).await?;
            let addr = listener.local_addr()?;
            let connection = token.map(|token| {
                let client = std::sync::Arc::new(twilight_http::Client::new(token.clone()));
                (token, client)
            });
            let auth = Auth::new(
                addr,
                guild,
                allow_local,
                connection.as_ref().map(|(_, client)| client.as_ref()),
            )
            .await?;
            let web_origin = auth.web_origin();
            let routes = web::router(app.clone(), auth, registry, allow_local);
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
        }
    }
    Ok(())
}
