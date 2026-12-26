mod support;

use std::borrow::Cow;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use nelfie::plugin::{
    Administrator, Binding, Catalog, DiscordGateway, InstanceId, Package, Registry, RunningPlugin,
};
use sha2::{Digest, Sha256};
use twilight_gateway::Intents;
use twilight_http::Client;
use twilight_model::channel::ChannelType;
use twilight_model::guild::Permissions;
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, GuildMarker, RoleMarker};
use wasm_encoder::{ComponentSection, CustomSection};

const MANIFEST: &str = "manifest_version: 1\nplugin:\n  id: __PLUGIN_ID__\n  version: 1.0.0\n  name: Stage 7 Live Test\n  description: One manual Discord integration run for Stage 7\nuse:\n  - core.plugin.config.get\n  - core.discord.message.get\n  - core.discord.message.send\n  - core.discord.message.edit\n  - core.discord.message.delete\n  - core.discord.attachment.read\n  - core.discord.event.subscribe\n  - core.discord.interaction.update\n  - core.discord.interaction.followup.send\n  - core.discord.voice.join\n  - core.discord.voice.leave\n  - core.discord.voice.state.get\n  - core.discord.voice.audio.send-i16\n  - core.discord.voice.audio.receive-i16\n";
const GUILD_ENV: &str = "NELFIE_STAGE7_GUILD_ID";
const TEXT_CHANNEL_ENV: &str = "NELFIE_STAGE7_TEXT_CHANNEL_ID";
const VOICE_CHANNEL_ENV: &str = "NELFIE_STAGE7_VOICE_CHANNEL_ID";
const OPENAI_MODEL_ENV: &str = "NELFIE_STAGE9_OPENAI_MODEL";
const ARTIFACT_DIR_ENV: &str = "NELFIE_STAGE9_ARTIFACT_DIR";
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// One opt-in live check covering the external Discord REST, Gateway and voice paths.
/// It creates a temporary plugin role and run-tagged messages, then removes both.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires explicit approval and a dedicated Discord test guild"]
async fn stage7_discord_live_integration() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_target(false)
        .without_time()
        .try_init();

    let dotenv_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".env");
    if dotenv_path.is_file() {
        dotenvy::from_path(&dotenv_path).context("load repository .env")?;
    }

    let token = env::var("DISCORD_TOKEN").context("DISCORD_TOKEN is not set")?;
    let guild = env_id(GUILD_ENV)?;
    let text_channel = env_id(TEXT_CHANNEL_ENV)?;
    let voice_channel = env_id(VOICE_CHANNEL_ENV)?;
    ensure!(
        text_channel != voice_channel,
        "test channels must be different"
    );

    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX epoch")?
        .as_nanos()
        .to_string();
    let marker = format!("Nelfie Stage7:{run_id}:MARKER");
    let prefix = format!("Nelfie Stage7:{run_id}:");
    let component = build_stage7_component(&run_id)?;
    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    Package::load(&engine, &catalog, &component)?;
    println!(
        "Live Discord test will use Guild {guild}, text channel {text_channel}, voice channel {voice_channel}."
    );
    println!("Do not post the marker until the test reports READY.");

    let client = Arc::new(Client::new(token.clone()));
    let bot_id = client
        .current_user()
        .await
        .context("identify the test Bot")?
        .model()
        .await
        .context("decode the test Bot identity")?
        .id
        .get();
    verify_channels(&client, guild, text_channel, voice_channel).await?;

    let registry = Arc::new(Mutex::new(Registry::in_memory(engine, catalog)?));
    let intents = Intents::GUILDS
        | Intents::GUILD_MESSAGES
        | Intents::GUILD_VOICE_STATES
        | Intents::MESSAGE_CONTENT;
    let mut gateway = Some(DiscordGateway::start(
        Arc::clone(&registry),
        token,
        intents,
    )?);

    let mut instance: Option<InstanceId> = None;
    let mut roles_to_delete = Vec::new();
    let mut plugin: Option<RunningPlugin> = None;

    let result = async {
        wait_for_gateway(gateway.as_ref().unwrap(), intents).await?;

        let prior_roles = role_ids(&client, guild).await?;
        let plugin_id = format!("stage7-live-{run_id}");
        let id = registry
            .lock()
            .map_err(|_| anyhow::anyhow!("registry lock poisoned"))?
            .register_with_discord(Administrator::Bot, guild, component)
            .await?;
        instance = Some(id.clone());

        let role_name = format!("Nelfie {plugin_id}");
        let created_roles = new_named_roles(&client, guild, &prior_roles, &role_name).await?;
        roles_to_delete = created_roles;
        ensure!(
            roles_to_delete.len() == 1,
            "could not identify the temporary plugin role"
        );
        let created_role = roles_to_delete[0];

        let permissions = Permissions::VIEW_CHANNEL
            | Permissions::READ_MESSAGE_HISTORY
            | Permissions::SEND_MESSAGES
            | Permissions::MANAGE_MESSAGES
            | Permissions::ATTACH_FILES
            | Permissions::CONNECT
            | Permissions::SPEAK;
        client
            .update_role(
                Id::<GuildMarker>::new(guild),
                Id::<RoleMarker>::new(created_role),
            )
            .permissions(permissions)
            .await
            .context("set permissions on the temporary plugin role")?;

        {
            let mut registry_guard = registry
                .lock()
                .map_err(|_| anyhow::anyhow!("registry lock poisoned"))?;
            for scope in GUILD_SCOPES {
                registry_guard.approve(Administrator::Guild(guild), &id, scope, None)?;
            }
            registry_guard.set_config(
                Administrator::Guild(guild),
                &id,
                &serde_json::json!({
                    "text_channel": text_channel,
                    "voice_channel": voice_channel,
                    "run_id": run_id,
                    "marker": marker,
                }),
            )?;
            let context = registry_guard.start(Administrator::Guild(guild), &id)?;
            drop(registry_guard);
            plugin = Some(RunningPlugin::launch(Arc::clone(&registry), context).await?);
        }

        wait_for_completion(&client, text_channel, bot_id, &prefix, &run_id).await
    }
    .await;

    let component_failure = if result.is_err() {
        failure_report(&client, text_channel, bot_id, &prefix)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let result = match (result, component_failure) {
        (Err(error), Some(report)) => {
            Err(error.context(format!("WASM Component reported {report}")))
        }
        (result, None) => result,
        (result, Some(_)) => result,
    };

    drop(plugin);
    let mut cleanup_errors = Vec::new();
    if let Some(id) = instance.as_ref()
        && let Ok(mut registry) = registry.lock()
        && let Err(error) = registry.unregister(Administrator::Bot, id)
    {
        cleanup_errors.push(format!("unregister plugin: {error:#}"));
    }
    if let Some(gateway) = gateway.take() {
        gateway.shutdown().await;
    }
    if let Err(error) =
        cleanup_messages(&client, text_channel, bot_id, &prefix, &[marker.as_str()]).await
    {
        cleanup_errors.push(format!("delete run-tagged messages: {error:#}"));
    }
    for role in roles_to_delete {
        if let Err(error) = client
            .delete_role(Id::<GuildMarker>::new(guild), Id::<RoleMarker>::new(role))
            .await
        {
            cleanup_errors.push(format!("delete temporary plugin role {role}: {error:#}"));
        }
    }

    if !cleanup_errors.is_empty() {
        let cleanup = cleanup_errors.join("; ");
        return match result {
            Ok(()) => anyhow::bail!("cleanup failed: {cleanup}"),
            Err(error) => Err(error.context(format!("cleanup also failed: {cleanup}"))),
        };
    }
    result?;
    Ok(())
}

/// One opt-in run for the packaged LM plugins against their real services.
/// No external request is made by the normal test suite.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires OpenAI credentials and a dedicated Discord test guild"]
async fn stage9_lm_chat_live_integration() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_target(false)
        .without_time()
        .try_init();

    let dotenv_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".env");
    if dotenv_path.is_file() {
        dotenvy::from_path(&dotenv_path).context("load repository .env")?;
    }

    let token = env::var("DISCORD_TOKEN").context("DISCORD_TOKEN is not set")?;
    let guild = env_id(GUILD_ENV)?;
    let text_channel = env_id(TEXT_CHANNEL_ENV)?;

    let model = env::var(OPENAI_MODEL_ENV).context("NELFIE_STAGE9_OPENAI_MODEL is not set")?;
    ensure!(
        !model.trim().is_empty(),
        "NELFIE_STAGE9_OPENAI_MODEL is empty"
    );
    let artifact_dir = env::var_os(ARTIFACT_DIR_ENV).map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("target/wasi-api-candidate"),
        PathBuf::from,
    );
    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    let mut candidates = Vec::new();
    for plugin_id in ["openai-provider", "lm-chat"] {
        let bytes = read_verified_candidate(&artifact_dir, plugin_id)?;
        let package = Package::load(&engine, &catalog, &bytes)
            .with_context(|| format!("load candidate package {plugin_id}"))?;
        ensure!(
            package.identity().id() == plugin_id,
            "candidate package identity does not match {plugin_id}"
        );
        candidates.push((plugin_id, bytes));
    }

    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX epoch")?
        .as_nanos()
        .to_string();
    let prefix = format!("Nelfie Stage9:{run_id}:");
    let marker = format!("{prefix}MARKER");
    let probe_component = build_stage9_component(&run_id)?;
    Package::load(&engine, &catalog, &probe_component)
        .context("validate the Stage 9 probe Component")?;

    println!("Stage 9 will use Guild {guild} and text channel {text_channel}.");
    println!("Candidate packages were verified against SHA256SUMS.txt.");

    let client = Arc::new(Client::new(token.clone()));
    let bot_id = client
        .current_user()
        .await
        .context("identify the test Bot")?
        .model()
        .await
        .context("decode the test Bot identity")?
        .id
        .get();
    verify_text_channel(&client, guild, text_channel).await?;

    let registry = Arc::new(Mutex::new(Registry::in_memory(engine, catalog)?));
    let intents = Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::MESSAGE_CONTENT;
    let mut gateway = Some(DiscordGateway::start(
        Arc::clone(&registry),
        token,
        intents,
    )?);

    let mut instances = Vec::new();
    let mut roles_to_delete = Vec::new();
    let mut running_plugins = Vec::new();
    let result = async {
        wait_for_gateway(gateway.as_ref().unwrap(), intents).await?;

        for (plugin_id, bytes) in &candidates {
            let prior_roles = role_ids(&client, guild).await?;
            let id = registry
                .lock()
                .map_err(|_| anyhow::anyhow!("registry lock poisoned"))?
                .register_with_discord(Administrator::Bot, guild, bytes)
                .await?;
            instances.push(id);

            let role_name = format!("Nelfie {plugin_id}");
            let created_roles = new_named_roles(&client, guild, &prior_roles, &role_name).await?;
            roles_to_delete.extend(created_roles.iter().copied());
            ensure!(
                created_roles.len() == 1,
                "could not identify role for {plugin_id}"
            );
            let role_id = created_roles[0];
            client
                .update_role(
                    Id::<GuildMarker>::new(guild),
                    Id::<RoleMarker>::new(role_id),
                )
                .permissions(Permissions::empty())
                .await
                .with_context(|| format!("set permissions on {plugin_id} role"))?;
        }

        let prior_roles = role_ids(&client, guild).await?;
        let probe_id = registry
            .lock()
            .map_err(|_| anyhow::anyhow!("registry lock poisoned"))?
            .register_with_discord(Administrator::Bot, guild, &probe_component)
            .await?;
        instances.push(probe_id.clone());
        let role_name = format!("Nelfie stage9-live-{run_id}");
        let created_roles = new_named_roles(&client, guild, &prior_roles, &role_name).await?;
        roles_to_delete.extend(created_roles.iter().copied());
        ensure!(
            created_roles.len() == 1,
            "could not identify the Stage 9 probe role"
        );
        let probe_role_id = created_roles[0];
        client
            .update_role(
                Id::<GuildMarker>::new(guild),
                Id::<RoleMarker>::new(probe_role_id),
            )
            .permissions(
                Permissions::VIEW_CHANNEL
                    | Permissions::READ_MESSAGE_HISTORY
                    | Permissions::SEND_MESSAGES,
            )
            .await
            .context("set permissions on the Stage 9 probe role")?;

        let openai_id = instance_by_plugin(&instances, "openai-provider")?;
        let chat_id = instance_by_plugin(&instances, "lm-chat")?;
        {
            let mut registry_guard = registry
                .lock()
                .map_err(|_| anyhow::anyhow!("registry lock poisoned"))?;
            for scope in STAGE9_PROBE_SCOPES {
                registry_guard.approve(Administrator::Guild(guild), &probe_id, scope, None)?;
            }
            registry_guard.approve_http(
                Administrator::Bot,
                &openai_id,
                &["https://api.openai.com"],
            )?;
            registry_guard.select(Administrator::Guild(guild), &openai_id, Binding::LmProvider)?;
            registry_guard.select(Administrator::Guild(guild), &chat_id, Binding::LmChat)?;
            registry_guard.set_config(
                Administrator::Guild(guild),
                &openai_id,
                &serde_json::json!({
                    "models": [{"id": model, "tools": false}]
                }),
            )?;
            registry_guard.set_config(
                Administrator::Guild(guild),
                &probe_id,
                &serde_json::json!({
                    "text_channel": text_channel,
                    "marker": marker,
                    "ready": format!("{prefix}READY"),
                    "pass": format!("{prefix}PASS"),
                    "fail_prefix": format!("{prefix}FAIL:")
                }),
            )?;

            let contexts = [
                registry_guard.start(Administrator::Guild(guild), &openai_id)?,
                registry_guard.start(Administrator::Guild(guild), &chat_id)?,
                registry_guard.start(Administrator::Guild(guild), &probe_id)?,
            ];
            drop(registry_guard);
            for context in contexts {
                running_plugins.push(RunningPlugin::launch(Arc::clone(&registry), context).await?);
            }
        }

        wait_for_stage9_completion(&client, text_channel, bot_id, &prefix, &marker).await
    }
    .await;

    let component_failure = if result.is_err() {
        failure_report(&client, text_channel, bot_id, &prefix)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let result = match (result, component_failure) {
        (Err(error), Some(report)) => {
            Err(error.context(format!("WASM Component reported {report}")))
        }
        (result, None) => result,
        (result, Some(_)) => result,
    };

    drop(running_plugins);
    let mut cleanup_errors = Vec::new();
    for id in instances.iter().rev() {
        if let Ok(mut registry_guard) = registry.lock()
            && let Err(error) = registry_guard.unregister(Administrator::Bot, id)
        {
            cleanup_errors.push(format!("unregister {}: {error:#}", id.plugin.id()));
        }
    }
    if let Some(gateway) = gateway.take() {
        gateway.shutdown().await;
    }
    if let Err(error) =
        cleanup_messages(&client, text_channel, bot_id, &prefix, &[marker.as_str()]).await
    {
        cleanup_errors.push(format!("delete run-tagged messages: {error:#}"));
    }
    for role in roles_to_delete {
        if let Err(error) = client
            .delete_role(Id::<GuildMarker>::new(guild), Id::<RoleMarker>::new(role))
            .await
        {
            cleanup_errors.push(format!("delete temporary plugin role {role}: {error:#}"));
        }
    }

    if !cleanup_errors.is_empty() {
        let cleanup = cleanup_errors.join("; ");
        return match result {
            Ok(()) => anyhow::bail!("cleanup failed: {cleanup}"),
            Err(error) => Err(error.context(format!("cleanup also failed: {cleanup}"))),
        };
    }
    result?;
    Ok(())
}

const GUILD_SCOPES: &[&str] = &[
    "core.discord.message.get",
    "core.discord.message.send",
    "core.discord.message.edit",
    "core.discord.message.delete",
    "core.discord.attachment.read",
    "core.discord.event.subscribe",
    "core.discord.interaction.update",
    "core.discord.interaction.followup.send",
    "core.discord.voice.join",
    "core.discord.voice.leave",
    "core.discord.voice.state.get",
    "core.discord.voice.audio.send-i16",
    "core.discord.voice.audio.receive-i16",
];

const STAGE9_PROBE_SCOPES: &[&str] = &[
    "core.discord.event.subscribe",
    "core.discord.message.get",
    "core.discord.message.send",
    "extension.lm.chat.session.create",
    "extension.lm.chat.session.run-turn",
    "extension.lm.chat.session.close",
];

fn read_verified_candidate(directory: &Path, plugin_id: &str) -> Result<Vec<u8>> {
    let file_name = format!("{plugin_id}.zip");
    let checksums_path = directory.join("SHA256SUMS.txt");
    let checksums = fs::read_to_string(&checksums_path)
        .with_context(|| format!("read candidate checksums from {}", checksums_path.display()))?;
    let expected = checksums
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let digest = fields.next()?;
            let name = fields.next()?;
            (name == file_name).then_some(digest)
        })
        .with_context(|| format!("{file_name} is missing from SHA256SUMS.txt"))?;
    let path = directory.join(&file_name);
    let bytes = fs::read(&path).with_context(|| format!("read candidate {}", path.display()))?;
    let actual = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>();
    ensure!(
        actual.eq_ignore_ascii_case(expected),
        "SHA-256 mismatch for candidate {file_name}"
    );
    Ok(bytes)
}

fn instance_by_plugin<'a>(instances: &'a [InstanceId], plugin_id: &str) -> Result<&'a InstanceId> {
    instances
        .iter()
        .find(|instance| instance.plugin.id() == plugin_id)
        .with_context(|| format!("registered plugin {plugin_id} was not found"))
}

fn env_id(name: &str) -> Result<u64> {
    let value = env::var(name).with_context(|| format!("{name} is not set"))?;
    let id = value
        .parse::<u64>()
        .with_context(|| format!("{name} must be a Discord snowflake"))?;
    ensure!(id != 0, "{name} must not be zero");
    Ok(id)
}

async fn verify_channels(
    client: &Client,
    guild: u64,
    text_channel: u64,
    voice_channel: u64,
) -> Result<()> {
    verify_text_channel(client, guild, text_channel).await?;

    let voice = client
        .channel(Id::<ChannelMarker>::new(voice_channel))
        .await
        .context("read voice test channel")?
        .model()
        .await
        .context("decode voice test channel")?;
    ensure!(
        voice.guild_id.map(Id::get) == Some(guild) && voice.kind == ChannelType::GuildVoice,
        "configured voice channel must be a Guild voice channel"
    );
    Ok(())
}

async fn verify_text_channel(client: &Client, guild: u64, text_channel: u64) -> Result<()> {
    let text = client
        .channel(Id::<ChannelMarker>::new(text_channel))
        .await
        .context("read text test channel")?
        .model()
        .await
        .context("decode text test channel")?;
    ensure!(
        text.guild_id.map(Id::get) == Some(guild) && text.kind == ChannelType::GuildText,
        "configured text channel must be a Guild text channel"
    );
    Ok(())
}

async fn wait_for_gateway(gateway: &DiscordGateway, requested: Intents) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(confirmed) = gateway.confirmed_intents() {
                ensure!(
                    confirmed.contains(requested),
                    "Discord Gateway did not confirm all requested intents"
                );
                ensure!(
                    gateway.message_content_ready(),
                    "Message Content Intent is not enabled for the Bot"
                );
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .context("timed out waiting for Discord Gateway READY")?
}

async fn role_ids(client: &Client, guild: u64) -> Result<HashSet<u64>> {
    Ok(client
        .roles(Id::<GuildMarker>::new(guild))
        .await?
        .models()
        .await?
        .into_iter()
        .map(|role| role.id.get())
        .collect())
}

async fn new_named_roles(
    client: &Client,
    guild: u64,
    prior: &HashSet<u64>,
    name: &str,
) -> Result<Vec<u64>> {
    Ok(client
        .roles(Id::<GuildMarker>::new(guild))
        .await?
        .models()
        .await?
        .into_iter()
        .filter(|role| role.name == name && !prior.contains(&role.id.get()))
        .map(|role| role.id.get())
        .collect())
}

async fn wait_for_completion(
    client: &Client,
    channel: u64,
    bot_id: u64,
    prefix: &str,
    run_id: &str,
) -> Result<()> {
    let ready = format!("{prefix}READY");
    let voice_ready = format!("{prefix}VOICE-READY");
    let passed = format!("{prefix}PASS");
    let failed = format!("{prefix}FAIL:");
    let attachment_ready = format!("{prefix}click-button");
    let interaction_ready = format!("{prefix}join-voice-and-speak");
    let mut announced_ready = false;
    let mut announced_attachment = false;
    let mut announced_interaction = false;
    let mut announced_voice = false;
    let mut last_phase = "waiting for Bot READY";

    let result = tokio::time::timeout(COMPLETION_TIMEOUT, async {
        loop {
            let messages = client
                .channel_messages(Id::<ChannelMarker>::new(channel))
                .limit(100)
                .await
                .context("read test channel while waiting for the live Component")?
                .models()
                .await
                .context("decode test channel messages")?;

            for message in &messages {
                if message.author.id.get() != bot_id || !message.content.starts_with(prefix) {
                    continue;
                }
                if message.content.starts_with(&failed) {
                    anyhow::bail!("the live Component reported {}", message.content);
                }
                if message.content.starts_with(&ready) && !announced_ready {
                    announced_ready = true;
                    last_phase = "waiting for the Marker message";
                    println!(
                        "READY. In the text channel, post exactly `Nelfie Stage7:{run_id}:MARKER`, then click the Continue Stage7 button."
                    );
                }
                if message.content.starts_with(&attachment_ready) && !announced_attachment {
                    announced_attachment = true;
                    last_phase = "waiting for the button click";
                    println!("Attachment upload, read, and edit preserving files passed. Click the button.");
                }
                if message.content.starts_with(&interaction_ready) && !announced_interaction {
                    announced_interaction = true;
                    last_phase = "waiting for the user to join voice";
                    println!("Button message update passed. Join the test voice channel.");
                }
                if message.content.starts_with(&voice_ready) && !announced_voice {
                    announced_voice = true;
                    last_phase = "waiting for speech in voice";
                    println!("The Bot joined voice. Speak briefly in the test voice channel.");
                }
                if message.content.starts_with(&passed) {
                    println!("The Discord integration run reported PASS.");
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => {
            anyhow::bail!("timed out waiting for the Discord integration run while {last_phase}")
        }
    }
}

async fn wait_for_stage9_completion(
    client: &Client,
    channel: u64,
    bot_id: u64,
    prefix: &str,
    marker: &str,
) -> Result<()> {
    let ready = format!("{prefix}READY");
    let passed = format!("{prefix}PASS");
    let failed = format!("{prefix}FAIL:");
    let mut announced_ready = false;
    let mut last_phase = "waiting for Bot READY";

    tokio::time::timeout(COMPLETION_TIMEOUT, async {
        loop {
            let messages = client
                .channel_messages(Id::<ChannelMarker>::new(channel))
                .limit(100)
                .await
                .context("read test channel while waiting for the Stage 9 Component")?
                .models()
                .await
                .context("decode test channel messages")?;

            for message in &messages {
                if message.author.id.get() != bot_id || !message.content.starts_with(prefix) {
                    continue;
                }
                if message.content.starts_with(&failed) {
                    anyhow::bail!("the Stage 9 Component reported {}", message.content);
                }
                if message.content.starts_with(&ready) && !announced_ready {
                    announced_ready = true;
                    last_phase = "waiting for the user marker";
                    println!("READY. Post exactly `{marker}` in the test text channel.");
                }
                if message.content.starts_with(&passed) {
                    println!("The Stage 9 LM and Discord integration reported PASS.");
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await
    .context(format!("timed out while {last_phase}"))?
}

async fn cleanup_messages(
    client: &Client,
    channel: u64,
    bot_id: u64,
    prefix: &str,
    markers: &[&str],
) -> Result<()> {
    let messages = client
        .channel_messages(Id::<ChannelMarker>::new(channel))
        .limit(100)
        .await?
        .models()
        .await?;
    for message in messages {
        if (message.author.id.get() == bot_id && message.content.starts_with(prefix))
            || markers.contains(&message.content.as_str())
        {
            client
                .delete_message(Id::<ChannelMarker>::new(channel), message.id)
                .await?;
        }
    }
    Ok(())
}

async fn failure_report(
    client: &Client,
    channel: u64,
    bot_id: u64,
    prefix: &str,
) -> Result<Option<String>> {
    let failed = format!("{prefix}FAIL:");
    let messages = client
        .channel_messages(Id::<ChannelMarker>::new(channel))
        .limit(100)
        .await?
        .models()
        .await?;
    Ok(messages
        .into_iter()
        .find(|message| message.author.id.get() == bot_id && message.content.starts_with(&failed))
        .map(|message| message.content))
}

fn append_manifest(component: &mut Vec<u8>, manifest: &str) {
    CustomSection {
        name: Cow::Borrowed("nelfie:manifest"),
        data: Cow::Borrowed(manifest.as_bytes()),
    }
    .append_to_component(component);
}

fn build_stage7_component(run_id: &str) -> Result<Vec<u8>> {
    let mut component = support::build_component(Some("discord_stage7_live_probe"))?;
    let plugin_id = format!("stage7-live-{run_id}");
    let manifest = MANIFEST.replace("__PLUGIN_ID__", &plugin_id);
    append_manifest(&mut component, &manifest);
    Ok(component)
}

fn build_stage9_component(run_id: &str) -> Result<Vec<u8>> {
    let mut component = support::build_component(Some("discord_stage9_live_probe"))?;
    let plugin_id = format!("stage9-live-{run_id}");
    let manifest = format!(
        "manifest_version: 1\nplugin:\n  id: {plugin_id}\n  version: 0.1.0\n  name: Stage 9 Live Integration Probe\n  description: One live check for the release candidate LM plugins\nuse:\n  - core.plugin.config.get\n  - core.discord.event.subscribe\n  - core.discord.message.get\n  - core.discord.message.send\n  - extension.lm.chat.session.create\n  - extension.lm.chat.session.run-turn\n  - extension.lm.chat.session.close\n"
    );
    append_manifest(&mut component, &manifest);
    Ok(component)
}

#[test]
fn stage7_live_probe_registers_and_approves_its_declared_scopes() -> Result<()> {
    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    let mut registry = Registry::in_memory(engine, catalog)?;
    for (component, scopes) in [
        (build_stage7_component("offline-check")?, GUILD_SCOPES),
        (
            build_stage9_component("offline-check")?,
            STAGE9_PROBE_SCOPES,
        ),
    ] {
        let id = registry.register(Administrator::Bot, 7, component)?;
        for scope in scopes {
            let approved = registry.approve(Administrator::Guild(7), &id, scope, None)?;
            ensure!(
                approved == [scope.to_string()],
                "live probe must declare {scope} as a Guild-admin scope"
            );
        }
    }
    Ok(())
}
