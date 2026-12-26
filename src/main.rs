use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use nelfie::plugin::{
    Administrator, Catalog, DiscordGateway, InstanceId, Registry, RunningPlugin, RunningPlugins,
};
use twilight_gateway::Intents;

mod plugin_admin;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let _ = dotenvy::dotenv();

    let arguments = env::args().skip(1).collect::<Vec<_>>();
    if arguments
        .first()
        .is_some_and(|argument| argument == "plugin")
    {
        return plugin_admin::run(&arguments[1..]).await;
    }

    run_bot().await
}

async fn run_bot() -> Result<()> {
    let token = env::var("DISCORD_TOKEN").context("DISCORD_TOKEN is required")?;
    let message_content_setting = match env::var("NELFIE_MESSAGE_CONTENT_INTENT") {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let message_content_intent = parse_message_content_setting(message_content_setting.as_deref())?;
    let guild_members_setting = match env::var("NELFIE_GUILD_MEMBERS_INTENT") {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let guild_members_intent = parse_optional_boolean_setting(
        "NELFIE_GUILD_MEMBERS_INTENT",
        guild_members_setting.as_deref(),
        false,
    )?;
    let data_dir = env::var_os("NELFIE_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data"));

    let engine = nelfie::runtime::engine()?;
    let _epoch_ticker = nelfie::runtime::spawn_epoch_ticker(engine.clone());
    let registry = Registry::open(&data_dir, engine, Catalog::new()?)?;
    let registry = Arc::new(Mutex::new(registry));
    let running_plugins: RunningPlugins = Arc::new(tokio::sync::Mutex::new(BTreeMap::new()));
    let gateway = DiscordGateway::start_managed(
        Arc::clone(&registry),
        token,
        requested_intents(message_content_intent, guild_members_intent),
        Arc::clone(&running_plugins),
    )
    .await?;
    gateway.wait_until_ready().await?;
    *running_plugins.lock().await = launch_enabled_plugins(&registry).await?;
    if let Err(error) = gateway.sync_commands().await {
        running_plugins.lock().await.clear();
        gateway.shutdown().await;
        return Err(error);
    }
    gateway.mark_plugins_ready();
    let running_count = running_plugins.lock().await.len();

    tracing::info!(
        data_dir = %data_dir.display(),
        message_content_intent,
        guild_members_intent,
        plugins = running_count,
        "Nelfie Core started"
    );
    tokio::signal::ctrl_c()
        .await
        .context("wait for shutdown signal")?;
    tracing::info!("shutting down Nelfie Core");
    running_plugins.lock().await.clear();
    gateway.shutdown().await;
    Ok(())
}

async fn launch_enabled_plugins(
    registry: &Arc<Mutex<Registry>>,
) -> Result<BTreeMap<InstanceId, RunningPlugin>> {
    let instances = registry
        .lock()
        .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?
        .enabled_instances();
    let mut running = BTreeMap::new();
    for instance in instances {
        let context = registry
            .lock()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?
            .start(Administrator::Bot, &instance)
            .with_context(|| format!("enable plugin {}", instance.plugin.id()))?;
        let plugin = RunningPlugin::launch(Arc::clone(registry), context)
            .await
            .with_context(|| format!("start plugin {}", instance.plugin.id()))?;
        running.insert(instance, plugin);
    }
    Ok(running)
}

fn parse_message_content_setting(value: Option<&str>) -> Result<bool> {
    parse_optional_boolean_setting("NELFIE_MESSAGE_CONTENT_INTENT", value, true)
}

fn parse_optional_boolean_setting(name: &str, value: Option<&str>, default: bool) -> Result<bool> {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None => Ok(default),
        Some("0" | "false" | "no" | "off") => Ok(false),
        Some("1" | "true" | "yes" | "on") => Ok(true),
        Some(_) => anyhow::bail!("{name} must be a boolean"),
    }
}

fn requested_intents(message_content: bool, guild_members: bool) -> Intents {
    let mut intents = Intents::GUILDS
        | Intents::GUILD_MESSAGES
        | Intents::GUILD_MESSAGE_REACTIONS
        | Intents::GUILD_VOICE_STATES;
    if message_content {
        intents |= Intents::MESSAGE_CONTENT;
    }
    if guild_members {
        intents |= Intents::GUILD_MEMBERS;
    }
    intents
}

#[cfg(test)]
mod tests {
    use twilight_gateway::Intents;

    use super::{parse_message_content_setting, parse_optional_boolean_setting, requested_intents};

    #[test]
    fn message_content_intent_is_enabled_by_default() {
        assert_eq!(parse_message_content_setting(None).unwrap(), true);
        assert_eq!(parse_message_content_setting(Some("true")).unwrap(), true);
        assert_eq!(parse_message_content_setting(Some("0")).unwrap(), false);
        assert!(parse_message_content_setting(Some("sometimes")).is_err());

        assert!(!requested_intents(false, false).contains(Intents::MESSAGE_CONTENT));
        assert!(requested_intents(true, false).contains(Intents::MESSAGE_CONTENT));
        assert!(!requested_intents(true, false).contains(Intents::GUILD_MEMBERS));
        assert!(requested_intents(true, true).contains(Intents::GUILD_MEMBERS));
        assert!(!parse_optional_boolean_setting("MEMBERS", None, false).unwrap());
        assert!(parse_optional_boolean_setting("MEMBERS", Some("enabled"), false).is_err());
    }
}
