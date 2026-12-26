use std::collections::{HashMap, HashSet};

use twilight_model::{
    channel::{
        ChannelType,
        permission_overwrite::{PermissionOverwrite as TwilightOverwrite, PermissionOverwriteType},
    },
    guild::Permissions,
    id::{
        Id,
        marker::{RoleMarker, UserMarker},
    },
};
use twilight_util::permission_calculator::PermissionCalculator;

#[derive(Clone, Copy, Debug)]
pub(crate) struct RolePermissions {
    pub id: u64,
    pub permissions: Permissions,
    pub position: i64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum OverwriteTarget {
    Role(u64),
    Member(u64),
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PermissionOverwrite {
    pub target: OverwriteTarget,
    pub allow: Permissions,
    pub deny: Permissions,
}

pub(crate) struct PermissionContext<'a> {
    pub guild_id: u64,
    pub plugin_role_id: u64,
    pub bot_id: u64,
    pub bot_role_ids: &'a [u64],
    pub roles: &'a [RolePermissions],
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct EffectivePermissions {
    pub plugin: Permissions,
    pub bot: Permissions,
}

pub(crate) struct ModerationContext {
    pub guild_id: u64,
    pub owner_id: u64,
    pub plugin_role_id: u64,
    pub bot_id: u64,
    pub bot_role_ids: Vec<u64>,
    pub permissions: EffectivePermissions,
    pub roles: Vec<RolePermissions>,
}

impl ModerationContext {
    pub fn can_moderate(&self, target_id: u64, target_role_ids: &[u64]) -> bool {
        if self.guild_id == 0
            || self.owner_id == 0
            || self.plugin_role_id == 0
            || self.bot_id == 0
            || target_id == 0
            || target_id == self.owner_id
            || target_id == self.bot_id
        {
            return false;
        }

        let Some(everyone) = self.roles.iter().find(|role| role.id == self.guild_id) else {
            return false;
        };
        let Some(plugin_role) = self
            .roles
            .iter()
            .find(|role| role.id == self.plugin_role_id)
        else {
            return false;
        };
        let Some(bot_top_role) =
            highest_role(self.guild_id, &self.bot_role_ids, &self.roles, everyone)
        else {
            return false;
        };
        let Some(target_top_role) =
            highest_role(self.guild_id, target_role_ids, &self.roles, everyone)
        else {
            return false;
        };

        role_is_higher(plugin_role, target_top_role, self.guild_id)
            && role_is_higher(bot_top_role, target_top_role, self.guild_id)
    }
}

fn highest_role<'a>(
    guild_id: u64,
    role_ids: &[u64],
    roles: &'a [RolePermissions],
    everyone: &'a RolePermissions,
) -> Option<&'a RolePermissions> {
    let mut highest = None;
    for role_id in role_ids {
        let role = roles.iter().find(|role| role.id == *role_id)?;
        if highest.is_none_or(|current| role_is_higher(role, current, guild_id)) {
            highest = Some(role);
        }
    }
    Some(highest.unwrap_or(everyone))
}

fn role_is_higher(left: &RolePermissions, right: &RolePermissions, guild_id: u64) -> bool {
    if left.id == guild_id {
        return false;
    }
    if right.id == guild_id {
        return true;
    }
    left.position > right.position || (left.position == right.position && left.id < right.id)
}

impl EffectivePermissions {
    pub fn both_have(&self, required: Permissions) -> bool {
        self.bot.contains(Permissions::ADMINISTRATOR)
            || (self.plugin.contains(required) && self.bot.contains(required))
    }

    pub fn can_view_channel(&self) -> bool {
        self.both_have(Permissions::VIEW_CHANNEL)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PermissionError {
    InvalidContext,
    MissingEveryoneRole,
    MissingPluginRole,
    MissingBotRole,
    UnknownOverwrite,
}

impl PermissionContext<'_> {
    pub fn validate(&self) -> Result<(), PermissionError> {
        if self.guild_id == 0
            || self.plugin_role_id == 0
            || self.plugin_role_id == self.guild_id
            || self.bot_id == 0
        {
            return Err(PermissionError::InvalidContext);
        }
        let roles = self
            .roles
            .iter()
            .map(|role| (role.id, role.permissions))
            .collect::<HashMap<_, _>>();
        if roles.len() != self.roles.len() {
            return Err(PermissionError::InvalidContext);
        }
        if !roles.contains_key(&self.guild_id) {
            return Err(PermissionError::MissingEveryoneRole);
        }
        if !roles.contains_key(&self.plugin_role_id) {
            return Err(PermissionError::MissingPluginRole);
        }
        let bot_roles = self.bot_role_ids.iter().copied().collect::<HashSet<_>>();
        if bot_roles.len() != self.bot_role_ids.len()
            || bot_roles.iter().any(|role| !roles.contains_key(role))
        {
            return Err(PermissionError::MissingBotRole);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn calculate(
        &self,
        overwrites: &[PermissionOverwrite],
    ) -> Result<EffectivePermissions, PermissionError> {
        self.calculate_for_channel(overwrites, Some(ChannelType::GuildText))
    }

    pub fn calculate_for_channel(
        &self,
        overwrites: &[PermissionOverwrite],
        channel: Option<ChannelType>,
    ) -> Result<EffectivePermissions, PermissionError> {
        self.validate()?;
        let everyone = self
            .roles
            .iter()
            .find(|role| role.id == self.guild_id)
            .ok_or(PermissionError::MissingEveryoneRole)?
            .permissions;
        let plugin_role = self
            .roles
            .iter()
            .find(|role| role.id == self.plugin_role_id)
            .ok_or(PermissionError::MissingPluginRole)?
            .permissions
            & !Permissions::ADMINISTRATOR;
        let role_permissions = self
            .roles
            .iter()
            .map(|role| (role.id, role.permissions))
            .collect::<HashMap<_, _>>();
        let plugin_roles = [(Id::<RoleMarker>::new(self.plugin_role_id), plugin_role)];
        let bot_roles = self.bot_role_ids.iter().copied().collect::<HashSet<_>>();
        let bot_roles = bot_roles
            .iter()
            .filter(|id| **id != self.guild_id)
            .map(|id| (Id::<RoleMarker>::new(*id), role_permissions[id]))
            .collect::<Vec<_>>();
        let overwrites = overwrites
            .iter()
            .map(|overwrite| {
                let (id, kind) = match overwrite.target {
                    OverwriteTarget::Role(id) => (id, PermissionOverwriteType::Role),
                    OverwriteTarget::Member(id) => (id, PermissionOverwriteType::Member),
                    OverwriteTarget::Unknown => return Err(PermissionError::UnknownOverwrite),
                };
                Ok(TwilightOverwrite {
                    id: Id::new(id),
                    kind,
                    allow: overwrite.allow,
                    deny: overwrite.deny,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let plugin_overwrites = overwrites
            .iter()
            .map(|overwrite| {
                if overwrite.kind == PermissionOverwriteType::Role
                    && overwrite.id.get() == self.guild_id
                {
                    TwilightOverwrite {
                        allow: Permissions::empty(),
                        ..*overwrite
                    }
                } else {
                    *overwrite
                }
            })
            .collect::<Vec<_>>();
        let permission = |user: u64,
                          everyone: Permissions,
                          roles: &[(Id<RoleMarker>, Permissions)],
                          overwrites: &[TwilightOverwrite]| {
            let calculator = PermissionCalculator::new(
                Id::<twilight_model::id::marker::GuildMarker>::new(self.guild_id),
                Id::<UserMarker>::new(user),
                everyone,
                roles,
            );
            match channel {
                Some(channel) => calculator.in_channel(channel, overwrites),
                None => calculator.root(),
            }
        };
        let plugin = permission(
            self.plugin_role_id,
            Permissions::empty(),
            &plugin_roles,
            &plugin_overwrites,
        );
        let bot = permission(self.bot_id, everyone, &bot_roles, &overwrites);

        Ok(EffectivePermissions { plugin, bot })
    }
}

#[cfg(test)]
mod tests {
    use twilight_model::guild::Permissions;

    use super::{
        EffectivePermissions, ModerationContext, OverwriteTarget, PermissionContext,
        PermissionError, PermissionOverwrite, RolePermissions,
    };

    const GUILD: u64 = 10;
    const PLUGIN_ROLE: u64 = 20;
    const BOT: u64 = 30;
    const BOT_ROLE: u64 = 40;

    fn roles() -> [RolePermissions; 3] {
        [
            RolePermissions {
                id: GUILD,
                permissions: Permissions::SEND_MESSAGES | Permissions::VIEW_CHANNEL,
                position: 0,
            },
            RolePermissions {
                id: PLUGIN_ROLE,
                permissions: Permissions::VIEW_CHANNEL,
                position: 1,
            },
            RolePermissions {
                id: BOT_ROLE,
                permissions: Permissions::READ_MESSAGE_HISTORY,
                position: 2,
            },
        ]
    }

    #[test]
    fn moderation_respects_owner_and_both_role_hierarchies() {
        let context = ModerationContext {
            guild_id: GUILD,
            owner_id: 1,
            plugin_role_id: PLUGIN_ROLE,
            bot_id: BOT,
            bot_role_ids: vec![BOT_ROLE],
            permissions: EffectivePermissions {
                plugin: Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS,
                bot: Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS,
            },
            roles: vec![
                RolePermissions {
                    id: GUILD,
                    permissions: Permissions::empty(),
                    position: 0,
                },
                RolePermissions {
                    id: PLUGIN_ROLE,
                    permissions: Permissions::empty(),
                    position: 2,
                },
                RolePermissions {
                    id: BOT_ROLE,
                    permissions: Permissions::empty(),
                    position: 4,
                },
                RolePermissions {
                    id: 41,
                    permissions: Permissions::empty(),
                    position: 1,
                },
                RolePermissions {
                    id: 19,
                    permissions: Permissions::empty(),
                    position: 2,
                },
                RolePermissions {
                    id: 21,
                    permissions: Permissions::empty(),
                    position: 2,
                },
            ],
        };

        assert!(context.can_moderate(100, &[]));
        assert!(context.can_moderate(100, &[41]));
        assert!(context.can_moderate(100, &[21]));
        assert!(!context.can_moderate(1, &[41]));
        assert!(!context.can_moderate(BOT, &[41]));
        assert!(!context.can_moderate(100, &[19]));
        assert!(!context.can_moderate(100, &[999]));
    }

    fn context<'a>(roles: &'a [RolePermissions], bot_roles: &'a [u64]) -> PermissionContext<'a> {
        PermissionContext {
            guild_id: GUILD,
            plugin_role_id: PLUGIN_ROLE,
            bot_id: BOT,
            bot_role_ids: bot_roles,
            roles,
        }
    }

    fn overwrite(
        target: OverwriteTarget,
        allow: Permissions,
        deny: Permissions,
    ) -> PermissionOverwrite {
        PermissionOverwrite {
            target,
            allow,
            deny,
        }
    }

    #[test]
    fn plugin_uses_only_its_role_and_applies_everyone_deny_then_role_override() {
        let roles = roles();
        let context = context(&roles, &[BOT_ROLE]);
        let result = context
            .calculate(&[
                overwrite(
                    OverwriteTarget::Role(GUILD),
                    Permissions::SEND_MESSAGES,
                    Permissions::VIEW_CHANNEL,
                ),
                overwrite(
                    OverwriteTarget::Role(PLUGIN_ROLE),
                    Permissions::VIEW_CHANNEL,
                    Permissions::READ_MESSAGE_HISTORY,
                ),
            ])
            .unwrap();

        assert!(result.plugin.contains(Permissions::VIEW_CHANNEL));
        assert!(!result.plugin.contains(Permissions::SEND_MESSAGES));
        assert!(!result.plugin.contains(Permissions::READ_MESSAGE_HISTORY));
    }

    #[test]
    fn bot_permissions_apply_everyone_roles_then_member_overwrite() {
        let roles = roles();
        let context = context(&roles, &[BOT_ROLE]);
        let result = context
            .calculate(&[
                overwrite(
                    OverwriteTarget::Role(GUILD),
                    Permissions::empty(),
                    Permissions::READ_MESSAGE_HISTORY,
                ),
                overwrite(
                    OverwriteTarget::Role(BOT_ROLE),
                    Permissions::READ_MESSAGE_HISTORY,
                    Permissions::SEND_MESSAGES,
                ),
                overwrite(
                    OverwriteTarget::Member(BOT),
                    Permissions::SEND_MESSAGES | Permissions::VIEW_CHANNEL,
                    Permissions::empty(),
                ),
            ])
            .unwrap();

        assert!(result.bot.contains(Permissions::READ_MESSAGE_HISTORY));
        assert!(result.bot.contains(Permissions::SEND_MESSAGES));
        assert!(result.bot.contains(Permissions::VIEW_CHANNEL));
    }

    #[test]
    fn member_channel_deny_removes_visibility_even_when_roles_allow_it() {
        let roles = roles();
        let result = context(&roles, &[BOT_ROLE])
            .calculate(&[overwrite(
                OverwriteTarget::Member(BOT),
                Permissions::empty(),
                Permissions::VIEW_CHANNEL,
            )])
            .unwrap();

        assert!(!result.can_view_channel());
    }

    #[test]
    fn bot_administrator_bypasses_channel_and_plugin_permission_gates() {
        let roles = [
            RolePermissions {
                id: GUILD,
                permissions: Permissions::empty(),
                position: 0,
            },
            RolePermissions {
                id: PLUGIN_ROLE,
                permissions: Permissions::ADMINISTRATOR,
                position: 1,
            },
            RolePermissions {
                id: BOT_ROLE,
                permissions: Permissions::ADMINISTRATOR,
                position: 2,
            },
        ];
        let context = context(&roles, &[BOT_ROLE]);
        let result = context
            .calculate(&[overwrite(
                OverwriteTarget::Role(PLUGIN_ROLE),
                Permissions::empty(),
                Permissions::VIEW_CHANNEL,
            )])
            .unwrap();

        assert!(result.bot.contains(Permissions::VIEW_CHANNEL));
        assert!(!result.plugin.contains(Permissions::ADMINISTRATOR));
        assert!(!result.plugin.contains(Permissions::VIEW_CHANNEL));
        assert!(result.can_view_channel());
    }

    #[test]
    fn missing_roles_and_unknown_overwrites_fail_closed() {
        let roles = roles();
        assert_eq!(
            context(&roles, &[99]).calculate(&[]).unwrap_err(),
            PermissionError::MissingBotRole
        );
        let mut missing_plugin_role = context(&roles, &[]);
        missing_plugin_role.plugin_role_id = 99;
        assert_eq!(
            missing_plugin_role.calculate(&[]).unwrap_err(),
            PermissionError::MissingPluginRole
        );
        assert_eq!(
            context(&roles, &[])
                .calculate(&[overwrite(
                    OverwriteTarget::Unknown,
                    Permissions::VIEW_CHANNEL,
                    Permissions::empty(),
                )])
                .unwrap_err(),
            PermissionError::UnknownOverwrite
        );
    }
}
