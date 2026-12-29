//! The names of the system services (OD420, SD-SPEC amendment 2026-12-17). A program that opens one of these in `/svc` **waits** in the registry
//! until the service has published it, as Fuchsia's component framework does: the registry answers the open at once and forwards the client's
//! endpoint when the service is there, so the client's first call is simply answered late. No client retries to reach a system service.

/// The services that are part of the system: `Fs::open` asks the registry to wait for these (`proto::file::registry::OPEN_WAIT`), and fails at
/// once for any other name. Volumes (`vol-uuid-<hex>`, `vol-<name>`) are not here: a name from `/etc/mounts` is opened with `Fs::open_waiting`.
pub const SYSTEM: &[&[u8]] = &[
    b"clock",
    b"random",
    b"net",
    b"net-priv",
    b"net-config",
    b"memd",
    b"unix",
];

/// Is `name` a system service?
pub fn is_system(name: &[u8]) -> bool {
    SYSTEM.contains(&name)
}
