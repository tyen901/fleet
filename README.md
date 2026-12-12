## Fleet

Fleet is an ARMA 3 modpack syncing and game launching tool that works on Windows and Linux. It is completely compatible with Swifty repositories.

Inspired by:

- Swifty: https://getswifty.net/
- Nimble: https://github.com/vitorhnn/nimble

### Building

The core, desktop app and CLI enable the `flux` feature by default. Flux is pinned
to a Git commit. Use `cargo build --workspace --locked` or `npm run build`.

`cargo build -p fleet --no-default-features --locked` explicitly builds the optional
UI-only app without the Flux backend.

`npm run build:no-flux` runs the optional build directly with Cargo. File
maintenance and launch-time file checks return `backend_unavailable` in this build.

`npm run render:ui` uses the Flux-enabled app with disposable configuration and
real operation failures against an unavailable local repository. The renderer
requires Windows WebView2's CDP endpoint. It never uses real profile files.

Both binaries accept `--config-dir <path>` to select their settings, profiles and
sync state explicitly. Runtime environment overrides and simulated operations are
not supported.

### Sync and repair

Use a dedicated folder for each profile. **Sync deletes extra files and
directories automatically, without prompting or making backups.** This also
applies when Update, Repair or Validate files starts a sync. Fleet leaves
private `.fleet` and `.flux` directories alone.

The first sync of an existing installation checks local files and reuses
matching data. A missing inventory means Fleet still needs to check the files.
If Fleet reports a corrupt inventory, use **Repair** or `fleet-cli sync` to
rebuild it from the folder. If a sync needs more disk space, Fleet reports the
minimum required, the available space and how much more to free.

### Operation progress

While Fleet walks the folder, it shows how many files it has found and their
combined size. Once reads begin, it reports bytes read, read speed and time
remaining as measurements become available. A search for reusable data in extra
files can revise the read total.

Desktop tasks use the shared progress component. The task heading sets one
13 px font style for the task label, centered percentage, and right-aligned ETA.
Lanes are 32 px tall and use the same 13 px type role for the label on the left,
amount in the center, and rate on the right. Tasks supply as many lanes as they
need and can omit measurements they do not have yet.

Scan and verification use one lane for discovery and reads. Sync shows
equal-height Download and Patch lanes that fill independently. Patch tracks
changed-file assembly and drives the overall percentage and ETA. Rates refresh
once per second using recent activity over a six-second window.

Checking for updates uses an indeterminate progress bar that clears as soon
as the check finishes. **Validate files** rescans and hashes local files.
Missing content or mismatches automatically continue into sync under the
same profile lock. Editing stays locked until workers finish,
including cancellation. Profile cards hide Launch and Join during checks,
sync, and verification. **Repair** syncs detected local damage, and
**Update** syncs a newer remote revision. When a profile is ready to launch,
Join requires a server. Progress clears after completion or cancellation,
and failures remain inline on the affected profile.
