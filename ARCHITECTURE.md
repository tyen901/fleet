# Fleet architecture

## Ownership

The [desktop app](apps/fleet) and [CLI](apps/fleet-cli) use
[fleet-core](crates/core) for profile, sync, and launch workflows. Keep shared
policy in core and presentation in the apps. [fleet-flux](crates/flux) adapts
Swifty manifests into ordered recipes and repository ranges. Fleet scans local files, verifies Swifty MD5 parts, and owns check results and the inventory. Flux consumes Fleet’s verified local recipes to plan and publish files.

## Operations

The desktop checks each installation independently of its remote update check.
Launch and Join can claim a running local check and keep the profile lock through
game startup. The remote check holds no lock. A manual check shares an active
request and reports any error without clearing a confirmed update.

Pass cancellation through to workers and keep concurrency and queues bounded.
Hold the profile operation lock until workers exit, including on cancellation.
Derive progress from work already performed and report completion from the
operation result.

## Target state

Fleet stores stamped recipes in `<target>/.fleet/swifty-inventory-v1.redb`. A fast check compares the namespace and current handle-derived stamps with cached recipes. Validation reads local payloads. Sync scans unknown and changed files, supplies available extents to Flux and records stamps returned by publication. When the folder already matches, Fleet finishes sync directly. A cold scan commits completed, stamped files in batches. Restarting sync reuses those observations and rereads the unfinished batch. Explicit byte verification always reads the requested files. Repository metadata stays in the application cache.

The manifest defines the entire destination. Sync removes extra files and
directories automatically, including when validation continues into sync.
Fleet places the materialization workspace in `<target>/.fleet/flux`.
The private names `.fleet` and `.flux` are excluded at every depth.
Flux owns the target lock, staged outputs and recovery bytes needed during
cyclic replacements. Fleet does not move or import old state.

A missing inventory makes fast checks inconclusive. A full scan can rebuild
the inventory from local files. An explicit sync (Repair, Update or Sync)
can recreate a corrupt database. Validation and the automatic sync following
validation cannot. Lock contention, incompatible database versions and I/O
failures leave the existing database in place.

## Errors

At application and updater boundaries, report failures with authored,
actionable messages and log technical details separately. `ApiError`
constructors accept static messages or format typed byte counts for an
insufficient-space error. Both apps display the same minimum, available
space and shortfall from the materialization plan.
