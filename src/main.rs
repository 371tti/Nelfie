use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use nelfie::{
    author,
    config::Values,
    package::{self, Package},
    registry::RegistryClient,
    runtime::Runtime,
};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(version, about = "Nelfie のプラグイン開発と公開")]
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
            let output = rt.invoke(&plugin, cmd, input, None).await?;
            let output = match output {
                nelfie::runtime::Output::SaveChannel(_, reply, _) => *reply,
                other => other,
            };
            let (text, buttons) = match output {
                nelfie::runtime::Output::Text(text, buttons) => (text, buttons),
                nelfie::runtime::Output::Embed(embed, buttons) => {
                    (nelfie::embed_text(&embed), buttons)
                }
                _ => anyhow::bail!("この応答には Discord への接続が必要です"),
            };
            for button in buttons {
                println!("ボタン　{}（{} 秒）", button.label, button.ttl_seconds);
            }
            println!("{text}");
        }
        Operation::Inspect { package } => {
            let plugin = Package::load(&Runtime::new()?, &fs::read(package)?)?;
            let mut listing = serde_json::to_value(plugin.listing())?;
            listing["budget"] = serde_json::to_value(
                nelfie::resources::Limits::default().budget(&plugin.manifest),
            )?;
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
    }
    Ok(())
}
