# Rust SDK API Inventory

This inventory keeps Rust ergonomics aligned with the generated WIT contract. SDK clients may group repeated workflows, but Core remains responsible for Guild, Plugin, Grant, resource ownership, and activation checks. Generated bindings remain available for uncommon calls.

| API family | WIT interfaces | Repeated work to abstract | SDK status |
|---|---|---|---|
| Platform settings and state | `plugin-config`, `storage-kv` | JSON decoding, default config, CAS retry, byte ownership | `PluginConfig` and `Storage` helpers implemented; Chat, Voice Channel, Cron, OpenAI Provider, and Document Tools use typed config. Chat and Voice Channel use KV helpers. |
| Platform information | `guild-plugins`, `runtime-info`, `discord-gateway-metrics`, `discord-guild`, `discord-current-user` | Cursor paging, identity fields, optional aggregate values | `GuildPlugins` provides bounded `all` / `fold` over typed Plugin identity and info; Bot Health uses it, and `platform_probe` exercises pagination. `Runtime` exposes uptime as `Duration`; Status and `platform_probe` use it. `DiscordGuild` reads the activation Guild and `BotIdentity` returns a typed `UserId`; Bot Health, Status, Chat, Cron, Voice Channel, and `discord_read_probe` use these wrappers. Gateway metrics remains available as a direct Core primitive; no built-in feature needs a shared metrics wrapper. |
| Discord reads and changes | `discord-guild`, `discord-current-user`, `discord-guild-channels`, `discord-channel`, `discord-typing`, `discord-message`, `discord-attachment`, `discord-reaction`, `discord-thread`, `discord-user-profile`, `discord-member`, `discord-guild-member`, `discord-ban` | Snowflake IDs, cursor loops, request builders, bounded attachments and responses | Core transparently serves complete cache hits for Guild / Channel / Message / User and permission inputs from its shared Gateway cache; cache misses, incomplete snapshots, and stale sessions fall back to the existing REST checks. Message retention is 50 per Channel. This changes no WIT or SDK permission contract: authorization remains fresh, and Plugin state / Scope Grants are never cached. Member caching is opt-in through `GUILD_MEMBERS`; the default path safely uses REST. Common bounded binary Stream reader validates declared length, enforces byte limits, and awaits completion; used by Chat, Attachment Tools, Document Tools, and OpenAI Provider. Channel-bound `DiscordMessages` provides typed get/list/send/edit/delete plus a fluent send request builder; Chat, Cron, Voice Channel, and the `discord_event_lm_chat_probe` SDK example use it. `DiscordChannel::get` and `DiscordGuildChannels::in_guild` are separate clients for their separate WIT capabilities; `DiscordTyping` binds a typed Channel ID and its `while_working` method refreshes the indicator every eight seconds until work completes, and Chat uses it for Mention and accepted Auto-reply generation. The caller supplies a delay Future, so Chat uses `PluginClock::sleep` and declares the automatic `core.wasi.clocks.monotonic-clock.wait-for` Scope; Cron uses typed Channel lookup, while Discord Tools and `discord_read_probe` use both. `DiscordAttachments` binds typed Channel/Message/Attachment IDs and offers raw Stream or bounded byte reads; Attachment Tools and `discord_read_probe` use it. `DiscordProfiles` binds typed User ID for global profile and bounded or raw image reads; `DiscordGuildMemberProfile` binds typed User ID to the activation Guild Member and exposes Member metadata plus bounded or raw Guild image reads. Discord Tools and `discord_read_probe` use both clients. `DiscordReactions` binds a Message and `DiscordThreads` binds a parent Channel for typed changes; Discord Tools and `discord_read_probe` use them. `DiscordGuildMembers` provides typed Member search; Discord Tools and `discord_read_probe` use it. Core owns Guild Slash Command registration and does not expose it as a Plugin SDK family. Kick/ban APIs remain direct WIT calls in the Core Probe because main has no user-facing moderation feature and those operations have no shared client workflow. |
| Discord events and interactions | `discord-event`, `discord-interaction`, `discord-interaction-attachment`, `discord-types` | Subscription filters, event streams, attachment completion, defer/respond/update flow, consistent cards and buttons | Typed event filter builders and Event Stream completion handling are used by Chat and Voice Channel. ID-bound Interaction client is used by Chat and Modal Builder for defer/respond/update/modal/original-edit/followup. `InteractionAttachments` binds the Interaction ID and typed Attachment ID for raw Stream or bounded byte reads; Chat, Document Tools, and `discord_interaction_probe` use it. `discord_ui_api!` provides a themed `Card` Builder for title, description, fields, action/link buttons and is used by Status plus the `discord_interaction_probe` SDK example. Core also normalizes Plugin Interaction replies to the shared Embed color; this adds no WIT Scope. Other bounded reads are used by Attachment Tools and OpenAI Provider; Chat also uses them for generated images. |
| Voice | `discord-voice`, `discord-voice-audio` | Connection ownership, explicitly typed PCM streams, completion Futures, leave on cancellation | One `voice_api!` wrapper exposes only `send_i16`, `send_f32`, `receive_i16`, and `receive_f32`; WIT frame and input types also carry the PCM format. Recommend f32 for sending because Songbird consumes f32 directly, and i16 for receiving because Songbird decodes to i16. Voice Channel uses `send_f32` and streams HTTP WAV chunks through an incremental decoder into a bounded f32 PCM Queue. Audio completion remains an explicit Future, and remote cleanup remains explicit because async work cannot run in `Drop`. |
| Commands | `command-service`, `command-autocomplete-service` | Typed invocation and autocomplete service contracts; SDK argument and choice helpers | Core synchronizes Manifest definitions and dispatches directly to the active Plugin service; registration and routing have no Plugin-facing WIT import, Binding, Scope, or SDK wrapper. `command_api!(discord_types)` generates Context, Args, typed Snowflake IDs, Autocomplete input, Attachment View, and Choice factories; Chat, Voice Channel, Cron, and `discord_command_probe` use it. `Autocomplete::args()` exposes the other arguments in the selected Subcommand. `choices()` matches its candidate type to the focused argument and enforces Discord's 25-choice limit; Chat returns model suggestions, Voice Channel provides speaker, style, and dictionary entries, and Cron suggests schedules and Job IDs. Root / Group / Subcommand / Argument descriptions and static Choice definitions stay in the Manifest and are registered by Core. The service interfaces are Plugin exports invoked only by Core, not Extension API families. |
| LM Provider, Chat, and Tools | `lm-provider-catalog`, `lm-provider-generation`, `lm-provider-image-generate`, `lm-chat-session`, `lm-chat-session-service`, `lm-tool`, `lm-tool-service`, `lm-types` | Capability filtering, paired Stream/Future completion, session lifecycle, tool JSON and attachments | Bounded cursor helpers with cycle/size checks are used by Chat and LM Chat. Typed `ToolInput` keeps JSON body and attachments together and is used by Document Tools and Time Tool. `Session` wraps create/fork/run/cancel/explicit-close with typed ownership; `finish_stream` consumes WIT events while polling the completion Future and is used by Chat and LM Chat. |
| Formatter and custom APIs | `discord-format`, `dynamic-dispatcher`, `dynamic-handler` | Draft construction, attachment streams, typed request/response conversion | Reusable `MessageDraft` builder is used by Chat, Voice Channel, Discord Reply, and the Formatter WASM probe. Typed CBOR `DynamicClient` binds Scope and contract Version when its Rust type is declared, then converts typed requests and responses through the dispatcher; the custom API provider/consumer probe uses it. These are extension-only API families with no corresponding mainline feature or built-in consumer; their reusable SDK workflows are covered by Loader-accepted WASM fixtures and integration tests. Do not add synthetic built-in consumers. |
| Lifecycle and standard WASI | `lifecycle` plus the standard WASI operations listed in [Core API](core-api.md#wasi) | Common clocks, HTTP bodies, filesystem handles, sockets, and cancellation | `PluginClock` wraps WASI time and sleep for Chat, Cron, LM Chat, and Ping. `wasi_http_api!::send_stream` returns status, headers, and an 8 KiB bounded-chunk `ResponseBody`; EOF awaits trailers, dropping it cancels its WIT Body Stream, and the existing `send` collects through this API under the same byte limit. Document Tools and OpenAI Provider use collection; Voice Channel consumes the stream directly. Filesystem and socket access remain direct WASI APIs where no shared workflow is established. |

## SDK API rules

- A wrapper must call the corresponding generated WIT binding and preserve its permission failures. It must not turn an SDK convenience method into an alternate authorization path.
- Keep resource ownership visible in types. Drop, cancellation, and completion semantics must remain explicit for subscriptions, attachments, Voice streams, HTTP bodies, and LM streams.
- Provide a low-level escape hatch when a Plugin needs an uncommon operation. Do not add one-off wrappers for a single caller.
- Let Plugins retain domain validation and user-facing error choices. Shared SDK helpers may decode data and remove protocol boilerplate, but they should not silently forgive invalid input.
- Keep Stream consumption and completion explicit. Convenience methods may drain or collect a stream, but must expose the final WIT result and preserve cancellation by dropping the underlying resource.
- Keep remote Session cleanup explicit where the guest runtime cannot perform async work during `Drop`; helpers should make `close` easy to call without implying guaranteed cleanup after task cancellation.
- Prefer small reusable methods and builders. Do not duplicate command-specific branching inside the SDK.

Implementation and evidence are tracked under [S8-P16](implementation/implementation-plan.md#stage-8-mainline-feature-parity).

The Dynamic SDK client fixes its Scope and contract Version in the Rust type declaration, then handles CBOR encoding and decoding:

~~~rust
nelfie_plugin_sdk::dynamic_api!(
    FixtureApi,
    dynamic_dispatcher,
    Request,
    Error,
    "extension.custom.fixture.probe",
    "1.0.0"
);

let result = FixtureApi::new().call::<_, bool>(&1_u64).await?;
~~~

Discord responses can use the UI Builder and then pass its draft to the existing Core-authorized Interaction or Message binding:

~~~rust
nelfie_plugin_sdk::discord_ui_api!(ui, discord_types, discord_interaction);

ui::Interaction::new(interaction_id)
    .respond(
        ui::Card::new("Status")
            .description("The operation completed.")
            .field("Runtime", "Linux", true)
            .button("Refresh", "status:refresh:v1")
            .link("Documentation", "https://example.com/docs"),
        true,
    )
    .await?;
~~~

Custom Button IDs are routed through the existing `button-invoked` Event. A Plugin must continue validating the invoking User, message, Guild, and action against its own operation; a Button ID is an action selector, not an authorization grant. Embeds, Buttons, and attachments still pass through Core's normal payload and permission validation.

## Remaining low-level bindings

The REST audit found no further repeated workflow that justifies a shared wrapper. `discord-member.get` and Guild member profile-image reads are grouped in `DiscordGuildMemberProfile`; kick and ban remain direct WIT calls in the Core Probe because main has no user-facing moderation operation. Gateway metrics stays a direct Core primitive after monitoring was excluded. Provider generation and image generation already expose typed WIT request records; SDK helpers cover their repeated cursor and stream-completion work. Uncommon one-to-one operations remain available through generated bindings.

Formatter and Custom Dynamic APIs are extension contracts rather than mainline user-facing features. The SDK examples (`discord_format_consumer_probe` and `consumer_probe`) and their provider/consumer integration tests exercise the real Core Package Loader path, Draft and attachment streaming, Scope/Version validation, and CBOR request/response conversion. They have no built-in consumer because `main` has no corresponding feature; adding one solely for SDK coverage would invent product behavior. Revisit the consumer mapping if a concrete mainline-derived workflow enters scope.

Consumer audit on 2026-12-04 rechecked `origin/main` at `b7f41ed57cf75ba84f79fceacb8bac31b9bbf1a9`. No mainline feature references the Formatter service or the Custom Dynamic API contract; these remain extension primitives with SDK and WASM fixture coverage but no eligible built-in consumer. Their P16e evidence is recorded in the implementation plan.
