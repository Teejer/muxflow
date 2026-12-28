# Vendored zbus 5.19.1

This is upstream `zbus` 5.19.1 from crates.io. Its changelog records the RUSTSEC-2026-0724 backport: unknown header fields and unknown message flags are ignored as required by D-Bus.

Only the files needed to build the crate are kept. The personal home path in one documentation example is replaced with `/home/user`; otherwise the upstream source is unchanged. Upstream author addresses are covered by `THIRD_PARTY_PATHS` in the repository privacy check, as they are for the other vendored upstream copies.

The local RustSec database still lists 5.19.1 as affected, so the workspace patches this release to a path dependency. That keeps `cargo deny check advisories` from reporting a known-fixed version. Remove this override when the advisory database records the fix.

Upstream source: https://github.com/z-galaxy/zbus
Upstream security change: https://github.com/z-galaxy/zbus/pull/2264
Upstream code is MIT, see `LICENSE`.
