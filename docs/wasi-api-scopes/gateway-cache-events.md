# Discord Cache and Event Workflows

This design reduces time from `MessageCreate` to the first VOICEVOX request while making cache reads reusable across Core Discord APIs. Core owns the cache and event fanout; no Plugin-specific cache or event exception is introduced.

## Current responsibilities and wait path

```mermaid
flowchart LR
    GW[Twilight Shard] --> D[Core dispatch_event]
    D --> F[bounded Core event broadcast]
    F --> S[Core Event subscription worker]
    S --> W[WASI Event Stream]
    W --> L[Voice Lifecycle: read one, process one]
    L --> M[message.get]
    M --> R1[REST: channel + roles + bot member + message]
    L --> H[VOICEVOX query + synthesis HTTP]
    H --> Q[bounded PCM queue]
    Q --> X[single mixer / Voice send stream]
```

`dispatch_event` currently sends `MessageCreate` to subscribers as a `MessageRef`. The Voice Lifecycle then awaits `process_message`, whose `message.get` performs authorization and REST work; `queue_speech` awaits the complete WAV-to-Voice stream before Lifecycle reads another event. The existing audio Queue is bounded, but it does not prevent this serial Event wait.

## Selected responsibilities

```mermaid
flowchart LR
    GW[Twilight Shard] --> C[Core Twilight cache update]
    C --> D[Core dispatch and authorization]
    D --> F[bounded Core event broadcast]
    F --> S[per-subscription filtering and authorization]
    S --> W[bounded WASI Event Stream]
    W --> L[Voice Lifecycle reader]
    L -->|try_send| E[bounded speech-event FIFO]
    L -->|try_send| B[bounded Button queue]
    E --> P[single FIFO speech coordinator]
    P -->|cache hit or safe REST fallback| M[message and permission context]
    P -->|reserve FIFO playback slot| Q[bounded playback queue]
    P -->|spawn within 4-slot bound| H[VOICEVOX HTTP/WAV producer]
    H -->|bounded PCM frames| X[single mixer / Voice send stream]
    B --> U[bounded Button worker]
```

The Core cache consumes each received Gateway event synchronously before any event broadcast or Plugin dispatch. A cache hit is used only when the requested object is present and the relevant cache state is trustworthy; incomplete data, cache misses, unconfirmed privileged intents, and reconnect invalidation use the existing REST route.

`MessageCreated(MessageRef)` remains the generic Event contract. The Core stores the full `MessageCreate` in Twilight's message cache first; the ordinary `message.get` API then reuses that cached message after its usual Guild, Scope, resource-ownership, and permission checks. This avoids a reading-only snapshot field and leaves Message Content Intent filtering in the existing `message.get` conversion path.

The Voice Lifecycle only routes events into bounded queues. A single FIFO coordinator handles MessageCreate and VoiceStateChanged in receive order, reads the small per-event context once, reserves a Voice playback slot, and starts a synthesis producer without waiting for synthesis or playback. Button work has a separate queue. The lifecycle lanes hold at most 4 speech / VoiceState events and 16 Buttons; a full lane drops the newest Gateway event. Synthesis producers are bounded by the four-slot playback capacity, send at most two PCM frames per producer through a bounded channel, and feed the existing one-connection / one-send-stream mixer. The mixer retains FIFO order and `parallel_count` grouping; `parallel_count` controls simultaneous PCM mixing, while up to four synthesis requests may be in flight behind the four-slot queue. `parallel_count` remains limited to 1–4.

Command-triggered system speech (`join`, `leave`, and configuration announcements) is awaited in the command request context so its HTTP and Voice work stays alive for the duration of that request. Lifecycle VoiceState announcements instead reserve a bounded playback slot from the FIFO worker; they do not make the Event reader wait for playback.

When a queue is full, the Gateway Event reader never waits for capacity: it drops the newest item for that lane. Queue capacities and the drop behavior are part of the documented overload contract. A failure in one producer is contained to that event; task cancellation drops its HTTP Body Stream and its reserved PCM producer.

## Core cache contents and validity

The shared Twilight `InMemoryCache` enables only Guild, Channel, Role, Member, User, and Message resources. Message retention is explicitly set to 50 messages per channel. Core does not cache Plugin settings, Scope Grants, Guild / Identity ownership, or authorization decisions.

| Resource | Cache use | Safe fallback / validity |
|---|---|---|
| Guild, Channel, Role | Guild metadata, visible Channel enumeration, Channel lookup and permission inputs | Use a known Guild snapshot for Guild/Role lists; individual Channel snapshots can be used independently. Incomplete Guild or Role lists use existing REST, and returned resource IDs are validated. Gateway updates refresh the entries. |
| Message | `message.get` and other Core APIs that need a recent message | A cache hit must match the requested Guild / Channel / Message. A miss or untrusted cache uses REST. `message.list` remains REST-backed because the cache is a bounded recent-message cache, not a history index. |
| Member | Bot role IDs for permission calculation when the Member snapshot is known complete | `GUILD_MEMBERS` is privileged and is not requested by default. Without it, the Bot's roles and single-Member reads use REST; Member search still requires the confirmed Intent. Partial message/event Members never establish Guild membership or authorization. |
| Voice State | Voice API state remains owned by Core's existing `VoiceHub`; cache storage is not used as an authorization shortcut | Intent confirmation and Channel permission checks remain independent. |

Cache updates from Gateway are trustworthy only in the current Gateway epoch. On Gateway reconnect, close, invalidated session, or Gateway receive error, Core clears Twilight cache state and completeness markers before publishing subsequent events. Resumed / Ready does not certify pre-disconnect state. Replayed events repopulate individual resources; aggregate resources are used only after a complete Gateway snapshot or REST list has rebuilt them. Subscriber broadcast lag remains a subscriber recovery condition and does not cause a different Plugin to inherit stale permissions.

`NELFIE_GUILD_MEMBERS_INTENT=true` opts into the privileged `GUILD_MEMBERS` intent, enabling Member cache use and Twilight's cache-backed permission calculator where a full member record is present. The default remains false; when absent or unconfirmed, REST supplies the bot's current member role list. Operators must enable Server Members Intent in the Discord Developer Portal before opting in. Message Content Intent behavior and its existing configuration are unchanged.

Permission calculations continue to distinguish the Bot's real Member from the Plugin's virtual Role. Twilight's permission calculator is used with cached Guild roles and Channel overwrites for the Bot when its Member is complete, and with the Plugin Role represented as a one-role member for the virtual Plugin permission set. Rich `member.get` data remains REST-backed because Twilight's compact cached Member is not the full response contract. Plugin `ADMINISTRATOR` remains stripped. Bot `ADMINISTRATOR` bypasses Discord permission bits and overwrites as before. Scope Grants, Guild/Identity/Role ownership, Gateway Intent checks, and private-thread membership rules remain independent Core checks.

The cache is shared by Core REST-backed APIs; this work adds no WIT or SDK cache interface and no new authorization fast path. Cache hits are transparent implementation details under the existing Core checks. Tests cover the cache's complete Guild / Channel / Role snapshots, MessageCreate retention, REST fallback selection, cache invalidation, and update-before-event-fanout ordering.

## Cancellation and isolation

Every lifecycle worker and synthesis producer belongs to the Plugin activation. Plugin stop, upgrade, Grant revocation, or Gateway subscription cancellation closes the bounded event queues, cancels workers, drops HTTP Body Streams, and releases outstanding playback producers. Core event subscriptions retain their per-Plugin bounded queue and retry/re-authorization behavior. A Voice Plugin error does not stop other subscriptions, commands, or event lanes.

Implementation status and Linux evidence are tracked in [S8-P21](implementation/implementation-plan.md#stage-8-mainline-feature-parity).
