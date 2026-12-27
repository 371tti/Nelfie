use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use serde::Deserialize;
use voicevox_engine_lite_downloader::{
    ONNXRUNTIME_TERMS, ONNXRUNTIME_VERSION, download, extract, install_file, install_tree,
    record_runtime_terms_acceptance, runtime_asset,
};

const MODEL_VERSION: &str = "0.17.0";
const MODEL_VERSION_FILE: &str = ".vvm-version";
const DICT_VERSION: &str = "1.11.1";
const DICT_FILES: [&str; 9] = [
    "COPYING",
    "char.bin",
    "left-id.def",
    "matrix.bin",
    "pos-id.def",
    "rewrite.def",
    "right-id.def",
    "sys.dic",
    "unk.dic",
];
#[derive(Deserialize)]
struct Release {
    assets: Vec<Asset>,
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
}

fn main() -> Result<()> {
    let Some((data_dir, mut models)) = options()? else {
        return Ok(());
    };
    models.sort();
    models.dedup();

    let client = Client::builder()
        .user_agent("VOICEVOX_ENGINE_LITE")
        .build()?;
    let data_dir = data_dir.canonicalize().or_else(|_| {
        fs::create_dir_all(&data_dir)?;
        data_dir.canonicalize()
    })?;
    let stage = data_dir.join(format!(".download-{}", std::process::id()));
    fs::create_dir(&stage).context("一時ディレクトリを作成できません")?;
    println!("ダウンローダー開始: {}", data_dir.display());

    let result = download_assets(&client, &data_dir, &stage, &models);
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
        return result;
    }
    fs::remove_dir_all(&stage)?;
    result
}

fn options() -> Result<Option<(PathBuf, Vec<String>)>> {
    let mut data_dir = PathBuf::from("data");
    let mut models = Vec::new();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => data_dir = args.next().context("--data-dir にパスが必要です")?.into(),
            "--model" => models.push(args.next().context("--model にファイル名が必要です")?),
            "--help" | "-h" => {
                println!(
                    "voicevox-engine-lite-downloader [--data-dir DIR] [--model NAME.vvm ...]\n既定: 固定版の全トーク VVM (Nemo を含む)"
                );
                return Ok(None);
            }
            _ => bail!("不明な引数: {arg}"),
        }
    }
    if models.iter().any(|name| !name.ends_with(".vvm")) {
        bail!("モデル名は .vvm ファイルを指定してください");
    }
    Ok(Some((data_dir, models)))
}

fn download_assets(client: &Client, data: &Path, stage: &Path, models: &[String]) -> Result<()> {
    let (runtime_archive, runtime_library) = runtime_asset()?;
    let need_runtime = !data.join("onnxruntime/lib").join(runtime_library).is_file();
    let dict_target = data.join("dict/open_jtalk_dic_utf_8-1.11");
    let need_dict = DICT_FILES
        .iter()
        .any(|file| !dict_target.join(file).is_file());
    let models_target = data.join("models");
    let release: Option<Release> = if models.is_empty()
        || models
            .iter()
            .any(|name| !models_target.join(name).is_file())
    {
        Some(
            client
                .get(format!(
                    "https://api.github.com/repos/VOICEVOX/voicevox_vvm/releases/tags/{MODEL_VERSION}"
                ))
                .send()?
                .error_for_status()?
                .json()?,
        )
    } else {
        None
    };
    let selected_models = if models.is_empty() {
        let mut names = release
            .as_ref()
            .context("VVM 配布情報を取得できません")?
            .assets
            .iter()
            .filter(|asset| is_talk_model(&asset.name))
            .map(|asset| asset.name.clone())
            .collect::<Vec<_>>();
        names.sort();
        if names.is_empty() {
            bail!("VOICEVOX/voicevox_vvm {MODEL_VERSION} に VVM モデルがありません");
        }
        if !names.iter().any(|name| name == "n0.vvm") {
            bail!("VOICEVOX/voicevox_vvm {MODEL_VERSION} に Nemo 用 n0.vvm がありません");
        }
        names
    } else {
        models.to_vec()
    };
    let installed_version = fs::read_to_string(models_target.join(MODEL_VERSION_FILE)).ok();
    let refresh_all_models =
        models.is_empty() && installed_version.as_deref().map(str::trim) != Some(MODEL_VERSION);
    let missing_models = selected_models
        .iter()
        .filter(|name| refresh_all_models || !models_target.join(name.as_str()).is_file())
        .collect::<Vec<_>>();
    let model_assets = missing_models
        .iter()
        .map(|name| {
            release
                .as_ref()
                .unwrap()
                .assets
                .iter()
                .find(|asset| asset.name.as_str() == name.as_str())
                .cloned()
                .with_context(|| {
                    format!("VOICEVOX/voicevox_vvm {MODEL_VERSION} に {name} がありません")
                })
        })
        .collect::<Result<Vec<_>>>()?;
    let model_download_bytes = model_assets.iter().map(|asset| asset.size).sum::<u64>();
    println!(
        "トーク VVM: {} 個を選択、{} 個を取得予定 ({:.2} GB){}",
        selected_models.len(),
        model_assets.len(),
        model_download_bytes as f64 / 1_000_000_000.0,
        if refresh_all_models {
            "。既存の VVM を全て入れ替えます"
        } else {
            ""
        }
    );

    if need_runtime {
        let archive = stage.join("onnxruntime.tgz");
        download(
            client,
            &format!(
                "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-{ONNXRUNTIME_VERSION}/{runtime_archive}"
            ),
            &archive,
        )?;
        extract(&archive, &stage.join("onnxruntime"), true)?;
    }
    if need_dict {
        let archive = stage.join("dict.tar.gz");
        download(
            client,
            &format!(
                "https://github.com/r9y9/open_jtalk/releases/download/v{DICT_VERSION}/open_jtalk_dic_utf_8-1.11.tar.gz"
            ),
            &archive,
        )?;
        extract(&archive, &stage.join("dict"), false)?;
    }
    if need_runtime || need_dict || !model_assets.is_empty() {
        if need_runtime {
            println!("{ONNXRUNTIME_TERMS}\n");
            fs::write(stage.join("onnxruntime-TERMS.txt"), ONNXRUNTIME_TERMS)?;
        }
        if need_dict {
            let terms = fs::read_to_string(stage.join("dict/open_jtalk_dic_utf_8-1.11/COPYING"))?;
            println!("--- Open JTalk dictionary COPYING ---\n{terms}\n");
        }
        if !model_assets.is_empty() {
            for name in ["TERMS.txt", "README.txt"] {
                let asset = release
                    .as_ref()
                    .unwrap()
                    .assets
                    .iter()
                    .find(|asset| asset.name == name)
                    .with_context(|| format!("モデル配布物に {name} がありません"))?;
                let file = stage.join(name);
                download(client, &asset.browser_download_url, &file)?;
                let text = fs::read_to_string(file)?;
                println!("--- {name} ---\n{text}\n");
            }
        }
        eprint!("上記の利用条件に同意して取得しますか？ [y/N] ");
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            bail!("利用条件への同意が確認できませんでした");
        }
    }

    for (index, asset) in model_assets.iter().enumerate() {
        println!(
            "VVM取得 {}/{}: {}",
            index + 1,
            model_assets.len(),
            asset.name
        );
        io::stdout().flush()?;
        download(
            client,
            &asset.browser_download_url,
            &stage.join(&asset.name),
        )?;
    }

    if need_runtime {
        install_tree(&stage.join("onnxruntime"), &data.join("onnxruntime"))?;
        install_file(
            &stage.join("onnxruntime-TERMS.txt"),
            &data.join("onnxruntime/TERMS.txt"),
        )?;
        record_runtime_terms_acceptance(data)?;
    }
    if need_dict {
        install_tree(&stage.join("dict"), &data.join("dict"))?;
    }
    if refresh_all_models {
        println!("既存 VVM を {} へ置き換えます", MODEL_VERSION);
        replace_vvm_files(&model_assets, stage, &models_target)?;
        for name in ["TERMS.txt", "README.txt"] {
            let staged = stage.join(name);
            if staged.is_file() {
                replace_file(&staged, &models_target.join(name))?;
            }
        }
        fs::write(models_target.join(MODEL_VERSION_FILE), MODEL_VERSION)?;
        println!(
            "VVM 更新完了: {} 個 ({MODEL_VERSION})",
            selected_models.len()
        );
    } else {
        for name in ["TERMS.txt", "README.txt"] {
            let staged = stage.join(name);
            if staged.is_file() {
                install_file(&staged, &models_target.join(name))?;
            }
        }
        for asset in model_assets {
            let file = stage.join(&asset.name);
            install_file(&file, &models_target.join(&asset.name))?;
        }
    }
    println!("アセットを {} に配置しました", data.display());
    Ok(())
}

fn is_talk_model(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".vvm") else {
        return false;
    };
    stem.starts_with('n') || stem.chars().next().is_some_and(|ch| ch.is_ascii_digit())
}

fn replace_vvm_files(assets: &[Asset], stage: &Path, models_dir: &Path) -> Result<()> {
    fs::create_dir_all(models_dir)?;
    let backup_dir = stage.join(".previous-vvm");
    fs::create_dir(&backup_dir)?;
    let old_files = fs::read_dir(models_dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("vvm"))
        })
        .collect::<Vec<_>>();

    let mut backups = Vec::new();
    for old_file in old_files {
        let backup = backup_dir.join(old_file.file_name().unwrap());
        if let Err(error) = fs::rename(&old_file, &backup) {
            restore_vvm_backups(&backups)?;
            return Err(error)
                .with_context(|| format!("既存 VVM を退避できません: {}", old_file.display()));
        }
        backups.push((backup, old_file));
    }

    let mut installed = Vec::new();
    for asset in assets {
        let source = stage.join(&asset.name);
        let target = models_dir.join(&asset.name);
        if let Err(error) = fs::rename(&source, &target) {
            rollback_vvm_replacement(&installed, &backups)?;
            return Err(error)
                .with_context(|| format!("新しい VVM を配置できません: {}", target.display()));
        }
        installed.push(target);
    }
    Ok(())
}

fn rollback_vvm_replacement(installed: &[PathBuf], backups: &[(PathBuf, PathBuf)]) -> Result<()> {
    for file in installed.iter().rev() {
        if file.exists() {
            fs::remove_file(file)?;
        }
    }
    restore_vvm_backups(backups)?;
    Ok(())
}

fn restore_vvm_backups(backups: &[(PathBuf, PathBuf)]) -> Result<()> {
    for (backup, original) in backups.iter().rev() {
        if backup.exists() {
            fs::rename(backup, original)?;
        }
    }
    Ok(())
}

fn replace_file(source: &Path, target: &Path) -> Result<()> {
    if target.exists() {
        fs::remove_file(target)?;
    }
    fs::rename(source, target).with_context(|| format!("更新できません: {}", target.display()))
}
