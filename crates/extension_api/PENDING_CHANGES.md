# Pending Changes

This is a list of pending changes to the Zed extension API that require a breaking change.

This list should be updated as we notice things that should be changed so that we can batch them up in a single release.

## vNext

### Slash Commands

- Rename `SlashCommand.tooltip_text` to `SlashCommand.menu_text`
  - We may even want to remove it entirely, as right now this is only used for featured slash commands, and slash commands defined by extensions aren't currently able to be featured.

### Language servers

- Add opt-in host-managed language server updates (`managed_updates = true` in a language server's manifest entry). Extensions using the unreleased v0.8.0 API expose separate local lookup, cached lookup, release resolution, and installation callbacks.
- Managed installation directories are relative to the extension work directory. Cached lookup receives `.` for legacy installations and a specific generation directory for managed installations. Use only that directory when resolving a managed command.
- Local and cached lookup must avoid network access and filesystem mutations. Cached commands must be independent of the worktree and reference the supplied installation directory (as the executable path or an absolute path argument for runtime-based servers). Return `Ok(None)` when the installation is absent. For runtime-based servers, use an already available runtime for cached lookup.
- Resolve an exact release identifier and install that release into the supplied empty directory. Do not replace or delete other installations. Return the same command that cached lookup returns for the new directory. Zed owns installation locks, activation, fallback, and cleanup. Do not enumerate or delete the reserved `.zed-lsp` directory. A legacy lookup using `.` must not return a managed installation. Zed retains legacy files while the extension is installed, since their ownership is not described by the manifest.
- Version resolution and installation run in a second extension instance. They must not depend on mutable state from the main instance; installation must be able to resolve the specified release identifier independently. Existing initialization options and workspace configuration callbacks remain on the main instance.
- Previously released API versions and non-opted-in servers continue to use `language_server_command`. During v0.8.0 development, extensions compiled against an earlier v0.8.0 WIT definition must be rebuilt.
