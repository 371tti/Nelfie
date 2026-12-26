use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use nelfie::plugin::{Administrator, Binding, Catalog, FilesystemDatabase, InstanceId, Registry};
use serde_json::Value;
use twilight_http::Client;

pub async fn run(arguments: &[String]) -> Result<()> {
    let Some(action) = arguments.first().map(String::as_str) else {
        return usage();
    };
    let arguments = &arguments[1..];
    let data_dir = env::var_os("NELFIE_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data"));
    if action == "upgrade" {
        return upgrade_packages(arguments, &data_dir);
    }
    let token = env::var("DISCORD_TOKEN").context("DISCORD_TOKEN is required")?;
    let mut registry = Registry::open(&data_dir, nelfie::runtime::engine()?, Catalog::new()?)?;
    registry.set_twilight_client(Arc::new(Client::new(token)))?;

    match action {
        "install" => {
            ensure!(
                arguments.len() >= 2,
                "install requires <guild-id> <package.zip>..."
            );
            let guild = parse_guild(&arguments[0])?;
            for path in &arguments[1..] {
                let package =
                    std::fs::read(path).with_context(|| format!("read package {path}"))?;
                let id = registry
                    .register_with_discord(Administrator::Bot, guild, package)
                    .await
                    .context("install plugin package")?;
                println!(
                    "Installed {} {} in guild {}",
                    id.plugin.id(),
                    id.plugin.version(),
                    id.guild
                );
            }
        }
        "approve" => {
            ensure!(
                arguments.len() >= 3,
                "approve requires <guild-id> <plugin-id> <scope-pattern>..."
            );
            let id = find_instance(&registry, &arguments[0], &arguments[1])?;
            let mut approved = Vec::new();
            for pattern in &arguments[2..] {
                approved.extend(registry.approve(Administrator::Bot, &id, pattern, None)?);
            }
            approved.sort();
            approved.dedup();
            println!("Approved {} for {}", approved.join(", "), id.plugin.id());
        }
        "approve-bot" => {
            ensure!(
                arguments.len() >= 3,
                "approve-bot requires <guild-id> <plugin-id> <scope-pattern>..."
            );
            let id = find_instance(&registry, &arguments[0], &arguments[1])?;
            let mut approved = Vec::new();
            for pattern in &arguments[2..] {
                approved.extend(registry.approve_bot_scopes(Administrator::Bot, &id, pattern)?);
            }
            approved.sort();
            approved.dedup();
            println!(
                "Approved Bot scopes {} for {}",
                approved.join(", "),
                id.plugin.id()
            );
        }
        "approve-http" => {
            ensure!(
                arguments.len() == 2,
                "approve-http requires <guild-id> <plugin-id>"
            );
            let id = find_instance(&registry, &arguments[0], &arguments[1])?;
            let status = registry.plugin_status(id.guild, id.plugin.id())?;
            ensure!(
                !status.http_origins.is_empty(),
                "Plugin manifest has no declared HTTP origins"
            );
            let origins = status
                .http_origins
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            registry.approve_http(Administrator::Bot, &id, &origins)?;
            println!("Approved HTTP origins for {}", id.plugin.id());
        }
        "bind" => {
            ensure!(
                arguments.len() >= 3 && (arguments.len() - 1).is_multiple_of(2),
                "bind requires <guild-id> <plugin-id> <binding> [<plugin-id> <binding>...]"
            );
            let guild = parse_guild(&arguments[0])?;
            for pair in arguments[1..].chunks_exact(2) {
                let id = registry.find_instance(guild, &pair[0])?;
                let binding = parse_binding(&pair[1])?;
                registry.select(Administrator::Bot, &id, binding)?;
                println!(
                    "Selected {} for {} in guild {}",
                    id.plugin.id(),
                    pair[1],
                    id.guild
                );
            }
        }
        "config" => {
            ensure!(
                arguments.len() == 3,
                "config requires <guild-id> <plugin-id> <json-file>"
            );
            let id = find_instance(&registry, &arguments[0], &arguments[1])?;
            let config: Value = serde_json::from_slice(
                &std::fs::read(&arguments[2]).with_context(|| format!("read {}", arguments[2]))?,
            )
            .context("parse plugin config JSON")?;
            registry.set_config(Administrator::Bot, &id, &config)?;
            println!(
                "Updated config for {} in guild {}",
                id.plugin.id(),
                id.guild
            );
        }
        "enable" => {
            ensure!(
                arguments.len() >= 2,
                "enable requires <guild-id> <plugin-id>..."
            );
            let guild = parse_guild(&arguments[0])?;
            for plugin_id in &arguments[1..] {
                let id = registry.find_instance(guild, plugin_id)?;
                let _context = registry.start(Administrator::Bot, &id)?;
                println!("Enabled {} in guild {}", id.plugin.id(), id.guild);
            }
        }
        "disable" => {
            ensure!(
                arguments.len() >= 2,
                "disable requires <guild-id> <plugin-id>..."
            );
            let guild = parse_guild(&arguments[0])?;
            for plugin_id in &arguments[1..] {
                let id = registry.find_instance(guild, plugin_id)?;
                registry.stop(Administrator::Bot, &id)?;
                println!("Disabled {} in guild {}", id.plugin.id(), id.guild);
            }
        }
        "list" => {
            ensure!(arguments.len() == 1, "list requires <guild-id>");
            let guild = parse_guild(&arguments[0])?;
            for (instance, enabled) in registry.installed_instances(guild) {
                println!(
                    "{} {} {}",
                    if enabled { "enabled" } else { "disabled" },
                    instance.plugin.id(),
                    instance.plugin.version()
                );
            }
        }
        other => bail!("unknown plugin command: {other}"),
    }
    Ok(())
}

fn upgrade_packages(arguments: &[String], data_dir: &PathBuf) -> Result<()> {
    ensure!(
        arguments.len() >= 2,
        "upgrade requires <guild-id> <package.zip>..."
    );
    let guild = parse_guild(&arguments[0])?;
    let database = FilesystemDatabase::open(data_dir)?;
    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    for path in &arguments[1..] {
        let package = std::fs::read(path).with_context(|| format!("read package {path}"))?;
        let id =
            Registry::upgrade_package_in_database(&database, guild, package, &engine, &catalog)
                .with_context(|| {
                    format!("upgrade {} in Guild {guild}", PathBuf::from(path).display())
                })?;
        println!(
            "Upgraded {} {} in Guild {}",
            id.plugin.id(),
            id.plugin.version(),
            id.guild
        );
    }
    Ok(())
}

fn find_instance(registry: &Registry, guild: &str, plugin_id: &str) -> Result<InstanceId> {
    let guild = parse_guild(guild)?;
    registry.find_instance(guild, plugin_id)
}

fn parse_binding(value: &str) -> Result<Binding> {
    match value {
        "lm-provider" => Ok(Binding::LmProvider),
        "lm-chat" => Ok(Binding::LmChat),
        other => bail!("unknown binding: {other}"),
    }
}

fn parse_guild(value: &str) -> Result<u64> {
    let guild = value
        .parse::<u64>()
        .context("guild ID must be a positive integer")?;
    ensure!(guild != 0, "guild ID must be a positive integer");
    Ok(guild)
}

fn usage<T>() -> Result<T> {
    bail!(
        "usage: nelfie plugin <install <guild-id> <zip>... | upgrade <guild-id> <zip>... | approve <guild-id> <plugin-id> <scope-pattern>... | approve-bot <guild-id> <plugin-id> <scope-pattern>... | approve-http <guild-id> <plugin-id> | bind <guild-id> <plugin-id> <binding> [<plugin-id> <binding>...] | config <guild-id> <plugin-id> <json-file> | enable|disable <guild-id> <plugin-id>... | list <guild-id>>"
    )
}
