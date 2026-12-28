//! File actions survive a tool chain but only apply to the delivered image.
use super::{
    App, Client, Component, Interaction, InteractionResponse, InteractionResponseType,
    MessageFlags, UserError, attachments, button_row, notice,
};
use anyhow::{Context, Result};
use std::sync::Arc;
use twilight_model::channel::message::AllowedMentions;

use twilight_model::channel::message::component::{
    ActionRow, SelectMenu, SelectMenuOption, SelectMenuType,
};

fn group(row: &Component) -> Option<&str> {
    let Component::ActionRow(row) = row else {
        return None;
    };
    let id = match row.components.first()? {
        Component::Button(b) => b.custom_id.as_deref()?,
        Component::SelectMenu(menu) => menu.custom_id.as_str(),
        _ => return None,
    };
    id.strip_prefix("e:")?.rsplit_once(':').map(|(g, _)| g)
}
pub(super) fn editable(rows: &[Component]) -> bool {
    rows.iter().any(|r| group(r).is_some())
}

pub(super) fn rows(controls: Vec<super::Control>) -> Vec<Component> {
    let (buttons, menus): (Vec<_>, Vec<_>) =
        controls.into_iter().partition(|c| c.choices.is_empty());
    let mut rows = if buttons.is_empty() {
        vec![]
    } else {
        button_row(buttons)
    };
    for menu in menus {
        let options = menu
            .choices
            .into_iter()
            .map(|v| SelectMenuOption {
                label: v.clone(),
                value: v,
                default: false,
                emoji: None,
                description: None,
            })
            .collect();
        let select = SelectMenu {
            kind: SelectMenuType::Text,
            options: Some(options),
            placeholder: Some(menu.label),
            custom_id: menu.custom_id,
            channel_types: None,
            default_values: None,
            disabled: false,
            id: None,
            max_values: Some(1),
            min_values: Some(1),
            required: None,
        };
        rows.push(Component::ActionRow(ActionRow {
            id: None,
            components: vec![Component::SelectMenu(select)],
        }));
    }
    rows
}

pub(super) async fn expire(
    update: impl IntoFuture<
        Output = Result<
            twilight_http::Response<twilight_model::channel::Message>,
            twilight_http::Error,
        >,
    >,
) {
    tokio::time::sleep(std::time::Duration::from_secs(300)).await;
    if let Err(err) = update.await
        && !matches!(err.kind(),twilight_http::error::ErrorType::Response{status,..} if status.get()==404)
    {
        eprintln!("期限切れの画像ボタンを非表示にできませんでした");
    }
}

pub(super) async fn respond(
    app: &App,
    http: &Arc<Client>,
    interaction: &Interaction,
    guild: u64,
    user: u64,
    custom_id: &str,
    choice: Option<&str>,
) -> Result<()> {
    let client = http.interaction(interaction.application_id);
    client
        .create_response(
            interaction.id,
            &interaction.token,
            &InteractionResponse {
                kind: InteractionResponseType::DeferredUpdateMessage,
                data: None,
            },
        )
        .await?;
    let result: Result<()> = async {
        let message = interaction.message.as_ref().context("添付先がありません")?;
        let mut components = message.components.clone();
        let key = custom_id
            .strip_prefix("e:")
            .and_then(|s| s.rsplit_once(':'))
            .context("操作がありません")?
            .0;
        let row = components
            .iter()
            .position(|r| group(r) == Some(key))
            .context("対象の操作がありません")?;
        components.retain(|r| group(r) != Some(key));
        let (ticket, mut image) = app
            .redraw(
                guild,
                message.channel_id.get(),
                user,
                (custom_id, choice),
                http.clone(),
                interaction.attachment_size_limit as usize,
            )
            .await?;
        let original = ticket.filename();
        let keep: Vec<_> = message
            .attachments
            .iter()
            .filter(|a| a.filename != original)
            .map(|a| a.id)
            .collect();
        if keep.len() + 1 != message.attachments.len() {
            ticket.restore(app, guild).await?;
            anyhow::bail!("差し替え対象がありません");
        }
        components.splice(row..row, rows(std::mem::take(&mut image.controls)));
        if let Err(error) = client
            .update_response(&interaction.token)
            .allowed_mentions(Some(&AllowedMentions::default()))
            .keep_attachment_ids(&keep)
            .attachments(&attachments(vec![image]))
            .components(Some(&components))
            .await
        {
            ticket.restore(app, guild).await?;
            return Err(error.into());
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let reason = if let Some(e) = error.downcast_ref::<crate::app::InteractionDenied>() {
            e.to_string()
        } else if let Some(e) = error.downcast_ref::<UserError>() {
            e.to_string()
        } else {
            eprintln!("Guild {guild} の画像の再描画に失敗しました");
            "画像を更新できませんでした。元の投稿を確認して再度お試しください。".into()
        };
        client
            .create_followup(&interaction.token)
            .flags(MessageFlags::EPHEMERAL)
            .allowed_mentions(Some(&AllowedMentions::default()))
            .embeds(&[notice::error(reason)])
            .await?;
    }
    Ok(())
}
