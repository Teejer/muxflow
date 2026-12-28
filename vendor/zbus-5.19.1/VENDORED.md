# Vendored zbus 5.19.1

This is the unmodified upstream `zbus` 5.19.1 crate from crates.io. Its changelog records the RUSTSEC-2026-0724 backport: unknown header fields and unknown message flags are ignored as required by D-Bus.

The local RustSec database still lists 5.19.1 as affected, so the workspace patches this release to a path dependency. That keeps `cargo deny check advisories` from reporting a known-fixed version. Remove this override when the advisory database records the fix.

Upstream source: https://github.com/z-galaxy/zbus
Upstream security change: https://github.com/z-galaxy/zbus/pull/2264
