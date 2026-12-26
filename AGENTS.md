# Agent Instructions

## Project objective

Rebuild the user-facing functionality available in `https://github.com/371tti/Nelfie`'s `main` branch as Nelfie's WASI plugin system. The current checkout is the `dev/0.2` worktree; treat `main` as the behavior and feature reference, and implement the new system in this checkout.

The goal is feature parity across the commands, LM tools, settings, and operational behavior users rely on. The work is not complete when the plugin runtime exists or when only the initial plugin set works: every relevant `main` feature must be mapped to a plugin, a Core API primitive, or an explicitly documented scope decision, then implemented and supported by evidence.

## Current development environment

Linux is the active development and verification environment. For now, use Linux as the target for builds, tests, packaging, and runtime checks. Windows-specific CI, tests, and compatibility checks are outside the current completion criteria.

- `NELFIE_STAGE7_GUILD_ID`, `NELFIE_STAGE7_TEXT_CHANNEL_ID`, and `NELFIE_STAGE7_VOICE_CHANNEL_ID` select targets only for the opt-in live integration test. Never use them as runtime Guild or Channel allowlists. Runtime management is available in any Guild where the Bot is installed; Plugins are installed per Guild, and their Channel access remains governed by declared Core Scopes and Discord permissions.

## Explicit scope decisions

- The built-in monitoring metrics feature from `main` is excluded by the user's decision on 2026-12-03. Do not recreate the `monitoring` plugin or TCP metrics endpoint. Keep useful Core primitives, including the Gateway metrics API, Runtime Info uptime, and Bot-approved WASI Sockets, available to other plugins. Keep `/ping`, `/status`, and `/bot-health` as separate user-facing features.

## Source of truth and planning

- Read `docs/README.md`, `docs/project-goal.md`, and the relevant architecture, API, runtime, manifest, and WIT documents before making design changes.
- Use `docs/wasi-api-scopes/implementation/implementation-plan.md` to track stage status and evidence. Its `Stage 8 Mainline feature parity` section is the primary feature inventory; `Stage 9` tracks release and normal-operation readiness.
- The implementation plan records a `main` reference commit from 2026-11-23. Recheck the current `main` branch when doing a new feature-parity audit, and update the plan if its feature inventory has changed.
- Keep the plan and implementation aligned. Mark an item complete only when its stated behavior and verification evidence are present; record limitations and remaining work explicitly.

## Implementation principles

- Keep code as short as practical without reducing behavior, safety, or readability. Reuse existing paths, avoid duplication, and add abstractions only when they make shared behavior simpler.
- Preserve the plugin architecture: Core owns Discord connectivity, WASI execution, authorization, and delivery; plugins compose APIs into user-facing features.
- Do not enable Wasmtime Fuel for Plugin execution. Use Engine epoch interruption with a 10 ms yield interval so async deadlines and cancellation can run without per-instruction fuel accounting. Limit each Plugin Store to one 256 MiB linear memory. Long-lived Lifecycle code remains cooperative and has no CPU-total quota; document this limitation rather than claiming a hard CPU cap.
- Optimize Plugin WASM for execution speed: Cargo Release uses opt-level 3, fat LTO, and one codegen unit; `wasm32-unknown-unknown` enables SIMD128; Wasmtime uses Cranelift Speed optimization and backtracking register allocation. Require a 64-bit host with virtual memory, use a stable linear-memory base and 4 GiB guard regions for bounds-check elision, and retain the 256 MiB StoreLimiter boundary.
- Core owns Slash Command registration, per-Guild synchronization, and Gateway dispatch directly to a Plugin's internal Command Service. Do not reintroduce a router Plugin, Binding, Extension API, or Grant for this infrastructure.
- Each plugin may register one primary Slash Command root, derived from `plugin.id`. Put multiple operations under that root as subcommands; do not give one plugin multiple roots.
- Give every Command root, group, subcommand, and argument a useful user-facing description. Use Manifest fixed choices for stable options and the typed Autocomplete hook for values that change at runtime; keep the Discord choice limit and Core validation intact.
- Core `/plugin` management should autocomplete every Plugin ID field and other bounded dynamic choices. In Guild context, derive the target Guild from the Interaction and let users omit the optional Guild ID; in Bot DM, require the explicit Guild ID at execution time and offer eligible Guilds as autocomplete choices.
- Add a Core API only when existing primitives cannot provide the required behavior or a new permission boundary is needed.
- Treat API definitions as evolving during development. When a contract cannot express a reusable behavior clearly, revise the WIT and implementation together; prefer general, composable semantics over caller-specific patches. For each change, state the behavior and permission boundary it improves, update SDK output and affected manifests/docs, and record compatibility or migration effects. Do not add fields, scopes, or special cases without a clear consumer and reusable contract.
- During active development, prioritize a clear and idiomatic contract over backward compatibility. Do not keep awkward names or add compatibility aliases solely for older Plugin packages; make breaking WIT / SDK changes consistently across Core, built-in Plugins, manifests, docs, and release artifacts, and record the impact. Preserve Guild- and Identity-owned data through the offline package-upgrade requirements below.
- When a Core or WIT contract change makes persisted Plugin packages unreadable, provide an offline package upgrade path before Registry restore. Re-key Guild- and Identity-owned state atomically, retain only still-declared and structurally compatible grants, remove stale bindings, and keep stable Core-owned Command records for same-root ID handoff. Do not silently discard all Plugin state to get past an obsolete package.
- Shape public APIs and the Rust SDK around idiomatic, typed, high-level workflows. Keep WIT as the cross-language contract, while SDK wrappers hide repetitive variant matching, resource plumbing, and protocol details behind reusable builders and methods. Apply the same principle to each API family instead of making Plugins reimplement common glue.
- Track SDK coverage by WIT API family in the implementation plan. For each family, provide reusable Rust wrappers for repeated workflows, preserve a direct-binding escape hatch for unusual cases, and keep Guild/plugin/grant ownership plus Stream cancellation explicit. For API families used by a mainline-derived feature, require a built-in Plugin and SDK example plus Core Package Loader acceptance. For extension-only APIs with no mainline consumer, document that scope and require an SDK fixture and Loader-accepted integration path; do not invent a built-in consumer just to satisfy coverage.
- Core-owned Event subscriptions must resume after transient Gateway, queue, permission-cache, or retryable REST failures with fresh intent and channel authorization checks. Document that Events during recovery may be lost; permanent permission or intent failures must remain visible to the Plugin without disabling unrelated command handling.
- Core owns one shared Twilight Discord cache for its REST-backed Discord APIs. Update it before Gateway event fanout, set explicit retention, and use cache data only when completeness and Gateway-session validity are known; otherwise use the existing REST path. Never cache authorization decisions, Grants, or ownership. `GUILD_MEMBERS` remains opt-in with safe REST fallback when it is absent or unconfirmed.
- Keep `docs/wasi-api-scopes/sdk-api-inventory.md` aligned with every WIT API family and the implementation plan; update its status as wrappers and Plugin migrations are verified.
- Keep scopes narrow and enforce Guild, plugin identity, activation generation, resource ownership, and grant boundaries in Core.
- Match existing `main` behavior at the user-facing capability level while following the v0.2 API and security contracts. Document deliberate behavior changes, such as data ownership or permission differences.
- Keep plugin manifests, SDK output, and Core package loading consistent. Update the relevant docs whenever a contract or feature decision changes.
- Treat Discord `ADMINISTRATOR` as a bypass for missing Discord permission bits and channel overwrites when Core performs a Plugin API permission check. Keep declared Scope Grants, Guild ownership, resource ownership, and Role hierarchy checks enforced.
- Core-authored user-facing Discord messages (guidance, results, and errors) should use Embeds by default, including Plugin management, approval DMs, and interaction failures. Use another surface only when Discord requires it, such as Modal fields or Autocomplete choices; do not reinterpret Plugin-authored message content as Core output. Approval DMs should offer direct Allow / Deny buttons and re-check the Guild Owner or Bot Admin when clicked. The `/plugin settings` modal is Core-owned and requires both Bot Admin and target-Guild Administrator; it manages the Plugin Role's supported Discord permission bits, exact manual Scope Grants, and HTTP Origins. Never grant `ADMINISTRATOR` to a Plugin Role.
- Persist failed Plugin Role deletions in a Guild-and-Role cleanup queue in the same transaction as Plugin uninstall. Treat Discord NotFound as already cleaned and retry queued deletions during Core startup.
- Keep `docs/wasi-api-scopes/main-command-event-inventory.md` aligned with the mainline command/event audit and track unresolved differences in Stage 8.
- Prefer feature-group integration evidence over duplicating a test for every command. Follow the implementation plan's stated completion criteria and record the exact verification performed.

## Completion standard

The project objective is complete when the current `main` feature inventory has been reconciled against the plugin system, all in-scope behavior has an implemented home and documented permission/configuration contract, release artifacts load through the Core package loader, and the remaining release and normal-operation items in the implementation plan are resolved for the Linux environment.
