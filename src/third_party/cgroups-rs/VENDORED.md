# Vendored cgroups-rs

Source: <https://github.com/kata-containers/cgroups-rs>, commit
`a830f86e33acec2f2fba2b8edb17cdc059d33cd2`, the commit this workspace pinned
before. License: MIT OR Apache-2.0, unchanged.

## Why it is here

Upstream still depends on zbus 5, which RUSTSEC-2026-0724 affects: a message
with an unknown header field cuts a program off from D-Bus. Only zbus 6.9.0 and
later has the fix.

## What differs from upstream

- `zbus` is `6.9`. zbus 6 has no blocking API, so
  `src/systemd/dbus/proxy.rs` runs each call inside `zbus::block_on`.
- The zbus 6 names for the wire types (`Variant`, `OwnedObjectPath`).
- `tests/`, `tools/`, `ci/` and the upstream workflows are not copied.
- Fixes for bugs upstream has at that commit:
  - `set_memory_v2` applies a reservation-only update and an unlimited (-1)
    limit, and a reservation on its own no longer touches swap.
  - `Manager::pids` no longer needs the memory controller.
  - A second PID added to a unit is a `u32` like the first.

## When to remove it

Delete this directory, and point `[patch.crates-io]` back at upstream or a
release, once one of those builds against zbus 6.9.0 or later and has the
fixes above.
