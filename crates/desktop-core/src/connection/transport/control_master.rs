use std::fmt;
use std::{
    collections::HashMap,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Condvar, Mutex, OnceLock, RwLock},
    thread,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{BridgeStderr, apply_control_lane_options, ssh_base};
use crate::connection::{ConnectionSpec, validate_ssh_target};

#[derive(Clone)]
struct SshMaster {
    target: String,
    config_path: Option<String>,
    socket: PathBuf,
    coordination: Arc<MasterCoordination>,
}

#[derive(Default)]
struct MasterCoordination {
    state: Mutex<SshMasterState>,
    changed: Condvar,
}

struct SshMasterState {
    lifecycle: MasterLifecycle,
    generation: u64,
    revalidation_generation: u64,
    leases: usize,
    idle_generation: u64,
    /// Establishments that failed back to back. Every one of them was a real
    /// authentication attempt against the server, which for a Duo-protected
    /// host means a push that timed out; the breaker uses this count.
    establish_failures: u32,
    /// How many times the breaker has opened, which sets the cooldown.
    breaker_trips: u32,
    breaker_opened: Option<Instant>,
    /// The user asked for this host to be tried again. Consumed by the next
    /// establishment, which gets past an open cooldown exactly once.
    manual_trial: bool,
}

impl Default for SshMasterState {
    fn default() -> Self {
        Self {
            lifecycle: MasterLifecycle::Idle,
            generation: 0,
            revalidation_generation: 0,
            leases: 0,
            idle_generation: 0,
            establish_failures: 0,
            breaker_trips: 0,
            breaker_opened: None,
            manual_trial: false,
        }
    }
}

/// The breaker opens after this many consecutive failed establishments, and
/// each cooldown doubles from the base up to the cap. A host whose
/// authentication genuinely cannot succeed (a pending Duo approval, a revoked
/// key) is retried at most six times an hour this way instead of once per
/// reconnect tick.
const BREAKER_FAILURE_THRESHOLD: u32 = 3;
const BREAKER_BASE_COOLDOWN: Duration = Duration::from_secs(600);
const BREAKER_MAX_COOLDOWN: Duration = Duration::from_secs(3_600);

/// Remaining lockout for this master, if the breaker is open.
fn breaker_remaining(state: &SshMasterState, now: Instant) -> Option<Duration> {
    let opened = state.breaker_opened?;
    let trips = state.breaker_trips.clamp(1, 6);
    let cooldown =
        (BREAKER_BASE_COOLDOWN.saturating_mul(1u32 << (trips - 1))).min(BREAKER_MAX_COOLDOWN);
    cooldown.checked_sub(now.duration_since(opened))
}

enum MasterLifecycle {
    Idle,
    Establishing,
    Ready {
        process: MasterProcess,
        needs_probe: bool,
    },
    Closing {
        in_flight: bool,
    },
}

enum MasterProcess {
    Owned(OwnedMaster),
    External,
    /// A live control master created by the user's own ssh_config, adopted for
    /// reuse. This process never kills or unlinks it.
    User,
}

struct OwnedMaster {
    started_at: Instant,
    child: Child,
    socket_identity: SocketIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

pub(in crate::connection) struct SshLease {
    master: SshMaster,
    route: LeaseRoute,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseRoute {
    Multiplexed,
    Direct,
}

impl SshLease {
    pub(in crate::connection) fn configure(
        &self,
        command: &mut Command,
        target: &str,
        config_path: Option<&str>,
    ) -> Result<(), String> {
        if self.master.target != target || self.master.config_path.as_deref() != config_path {
            return Err("SSH control-master lease does not match the requested profile".into());
        }
        if self.route == LeaseRoute::Direct {
            command.args(["-o", "ControlMaster=no", "-o", "ControlPath=none"]);
        } else {
            command.arg("-S").arg(&self.master.socket);
        }
        Ok(())
    }

    pub(in crate::connection) fn require_revalidation(&self) {
        let mut state = self.master.coordination.state.lock().unwrap();
        state.revalidation_generation = state.revalidation_generation.wrapping_add(1);
        if let MasterLifecycle::Ready { needs_probe, .. } = &mut state.lifecycle {
            *needs_probe = true;
        }
        self.master.coordination.changed.notify_all();
    }

    pub(in crate::connection) fn control_socket(&self) -> Option<&Path> {
        (self.route == LeaseRoute::Multiplexed).then_some(self.master.socket.as_path())
    }
}

impl Drop for SshLease {
    fn drop(&mut self) {
        release_control_master(&self.master, transport_preferences().own_master_idle);
    }
}

/// The SSH transport settings from Settings → Connection, with what headless
/// runs need layered over them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SSHTransportPreferences {
    /// Borrow a live control master the user's own ssh_config created — and
    /// its authentication — instead of authenticating one of our own. For a
    /// Duo-protected host this is the difference between one push per login
    /// and one per connection burst.
    pub adopt_user_masters: bool,
    /// How long an owned master is kept warm after the last lease releases
    /// it. Short windows re-authenticate (and re-push) on every burst.
    pub own_master_idle: Duration,
    /// Stop spawning ssh after repeated failed establishments until the
    /// breaker's cooldown has passed.
    pub retry_breaker: bool,
}

/// The idle window before the app tears down its own master. It was 60
/// seconds, which made every return to the app a fresh authentication. It is
/// deliberately not much longer: a day-old master on a laptop host is usually
/// a sleep-wedged one, and a borrowed wedge costs a stalled reconnect, where
/// a clean teardown costs one deliberate authentication.
const DEFAULT_OWN_MASTER_IDLE: Duration = Duration::from_secs(60 * 60);

impl Default for SSHTransportPreferences {
    fn default() -> Self {
        Self {
            adopt_user_masters: true,
            own_master_idle: DEFAULT_OWN_MASTER_IDLE,
            retry_breaker: true,
        }
    }
}

fn transport_preferences() -> SSHTransportPreferences {
    *SSH_TRANSPORT_PREFERENCES
        .get_or_init(|| RwLock::new(SSHTransportPreferences::default()))
        .read()
        .unwrap()
}

/// The app-facing setter. Environment variables override the pushed values so
/// a headless run or a debugging session can pin the transport without editing
/// saved app state.
pub fn set_ssh_transport_preferences(mut preferences: SSHTransportPreferences) {
    if let Ok(value) = std::env::var("MUXFLOW_SSH_ADOPT_USER_MASTERS") {
        preferences.adopt_user_masters = value.trim() != "0";
    }
    if let Ok(value) = std::env::var("MUXFLOW_SSH_CONTROL_MASTER_IDLE_SECS")
        && let Some(idle) = parse_idle_timeout(&value)
    {
        preferences.own_master_idle = idle;
    }
    if let Ok(value) = std::env::var("MUXFLOW_SSH_RETRY_BREAKER") {
        preferences.retry_breaker = value.trim() != "0";
    }
    let lock =
        SSH_TRANSPORT_PREFERENCES.get_or_init(|| RwLock::new(SSHTransportPreferences::default()));
    *lock.write().unwrap() = preferences;
}

static SSH_TRANSPORT_PREFERENCES: OnceLock<RwLock<SSHTransportPreferences>> = OnceLock::new();

/// The idle window from `MUXFLOW_SSH_CONTROL_MASTER_IDLE_SECS`, kept between
/// one second and a week so a typo cannot park a master forever or spin the
/// reaper.
fn parse_idle_timeout(value: &str) -> Option<Duration> {
    let seconds: u64 = value.trim().parse().ok()?;
    (1..=604_800)
        .contains(&seconds)
        .then(|| Duration::from_secs(seconds))
}

#[derive(Default)]
struct SshMasterRegistry {
    masters: HashMap<PathBuf, SshMaster>,
    closing: bool,
}

static SSH_MASTERS: OnceLock<Mutex<SshMasterRegistry>> = OnceLock::new();

fn ssh_masters() -> &'static Mutex<SshMasterRegistry> {
    SSH_MASTERS.get_or_init(|| Mutex::new(SshMasterRegistry::default()))
}

/// The user asked for this host to be reached again, right now, from the
/// Reconnect control. One establishment gets past an open breaker cooldown;
/// see the note in the breaker check inside `coordinate_master_state`. An
/// entry that does not exist yet needs nothing: a target never tried has
/// nothing to cool down.
pub fn grant_ssh_master_retrial(connection: &ConnectionSpec) {
    let ConnectionSpec::Ssh {
        target,
        config_path,
        ..
    } = connection
    else {
        return;
    };
    let masters = ssh_masters().lock().unwrap();
    if let Some(master) = masters.masters.values().find(|entry| {
        entry.target == *target && entry.config_path.as_deref() == config_path.as_deref()
    }) {
        master.coordination.state.lock().unwrap().manual_trial = true;
        master.coordination.changed.notify_all();
    }
}

pub(in crate::connection) fn acquire_control_master(
    connection: &ConnectionSpec,
) -> Result<Option<SshLease>, String> {
    acquire_control_master_cancellable(connection, false, || false)
}

pub(in crate::connection) fn acquire_control_master_cancellable(
    connection: &ConnectionSpec,
    after_resume: bool,
    cancelled: impl Fn() -> bool,
) -> Result<Option<SshLease>, String> {
    let ConnectionSpec::Ssh {
        profile_id,
        target,
        config_path,
    } = connection
    else {
        return Ok(None);
    };
    let socket = ssh_profile_control_socket(profile_id, target, config_path.as_deref())?;
    if let Some(lease) =
        adopt_user_control_master(target, config_path.as_deref(), &socket, &cancelled)?
    {
        return Ok(Some(lease));
    }
    let lease = ensure_control_master_entry(
        target,
        config_path.as_deref(),
        &socket,
        after_resume,
        &cancelled,
    )?;
    Ok(Some(lease))
}

#[path = "control_master/socket.rs"]
mod socket;
pub(in crate::connection) use socket::ssh_profile_control_socket;
#[cfg(test)]
use socket::{control_socket_binds, ssh_profile_control_socket_in};
use socket::{
    process_socket_namespace, validate_control_socket, validated_control_socket_identity,
};

#[path = "control_master/orphans.rs"]
mod orphans;
pub use orphans::spawn_orphan_reaper;

pub(in crate::connection) fn acquire_control_master_for_socket(
    target: &str,
    config_path: Option<&str>,
    socket: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<SshLease, String> {
    ensure_control_master_entry(target, config_path, socket, false, cancelled)
}

fn master_entry(
    target: &str,
    config_path: Option<&str>,
    socket: &Path,
) -> Result<SshMaster, String> {
    let mut masters = ssh_masters().lock().unwrap();
    if masters.closing {
        return Err("SSH control masters are closing; retry connection setup".into());
    }
    Ok(masters
        .masters
        .entry(socket.to_owned())
        .or_insert_with(|| SshMaster {
            target: target.into(),
            config_path: config_path.map(ToOwned::to_owned),
            socket: socket.to_owned(),
            coordination: Arc::new(MasterCoordination::default()),
        })
        .clone())
}

fn ensure_control_master_entry(
    target: &str,
    config_path: Option<&str>,
    socket: &Path,
    after_resume: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<SshLease, String> {
    crate::perf_log::record_remote_operation(
        crate::perf_log::RemoteOperation::ControlMasterEnsureAttempt,
    );
    let result =
        ensure_control_master_entry_inner(target, config_path, socket, after_resume, cancelled);
    if result.is_err() {
        crate::perf_log::record_remote_operation(
            crate::perf_log::RemoteOperation::ControlMasterFailure,
        );
    }
    result
}

fn ensure_control_master_entry_inner(
    target: &str,
    config_path: Option<&str>,
    socket: &Path,
    after_resume: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<SshLease, String> {
    validate_control_socket(socket)?;
    let master_entry = master_entry(target, config_path, socket)?;
    reserve_control_master(&master_entry)?;
    {
        let mut state = master_entry.coordination.state.lock().unwrap();
        match validated_control_socket_identity(socket) {
            Ok(Some(_)) if matches!(state.lifecycle, MasterLifecycle::Idle) => {
                state.lifecycle = MasterLifecycle::Ready {
                    process: MasterProcess::External,
                    needs_probe: true,
                };
            }
            Ok(_) => {}
            Err(error) => {
                drop(state);
                release_control_master(&master_entry, transport_preferences().own_master_idle);
                return Err(error);
            }
        }
    }
    // Only contenders for this exact socket wait here. The process-global map
    // lock has already been released, so a slow ProxyJump/authentication flow
    // for one profile cannot serialize another profile's subprocesses.
    let outcome = match coordinate_master(&master_entry, after_resume, cancelled) {
        Ok(outcome) => outcome,
        Err(error) => {
            release_control_master(&master_entry, transport_preferences().own_master_idle);
            return Err(error);
        }
    };
    if outcome.reused {
        crate::perf_log::record_remote_operation(
            crate::perf_log::RemoteOperation::ControlMasterReuseSuccess,
        );
    }
    Ok(SshLease {
        master: master_entry,
        route: if outcome.direct {
            LeaseRoute::Direct
        } else {
            LeaseRoute::Multiplexed
        },
    })
}

fn coordinate_master(
    master: &SshMaster,
    after_resume: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<CoordinationOutcome, String> {
    let target = &master.target;
    let config_path = master.config_path.as_deref();
    let socket = &master.socket;
    let control_cancelled = || cancelled() || master_is_closing(master);
    let outcome = coordinate_master_state(
        master,
        cancelled,
        |process, needs_probe| match process {
            MasterProcess::Owned(owned) => {
                let child_live = owned
                    .child
                    .try_wait()
                    .map_err(|error| error.to_string())?
                    .is_none();
                let current_identity = validated_control_socket_identity(socket)?;
                if current_identity.is_some() && current_identity != Some(owned.socket_identity) {
                    return Ok(MasterLiveness::ReclassifyExternal);
                }
                if !child_live || current_identity.is_none() {
                    return Ok(MasterLiveness::Replace);
                }
                if !needs_probe {
                    return Ok(MasterLiveness::Live);
                }
                match check_control_master(target, config_path, socket, &control_cancelled) {
                    Ok(true) => Ok(MasterLiveness::Live),
                    Ok(false) => Ok(MasterLiveness::Replace),
                    Err(ControlCommandError::Cancelled) => {
                        Err(ControlCommandError::Cancelled.to_string())
                    }
                    Err(_) => Ok(MasterLiveness::Replace),
                }
            }
            // A responsive socket can still belong to another ADE process,
            // whose local lease count cannot include this bridge. Reusing it
            // would let that owner tear it down underneath us. External
            // sockets are therefore preserved but always bypassed directly.
            // An adopted user master reaches here only if its entry raced
            // into the coordination loop; the same conservative bypass
            // applies.
            MasterProcess::External | MasterProcess::User => external_master_liveness(socket),
        },
        || {
            establish_control_master(
                target,
                config_path,
                socket,
                &control_cancelled,
                after_resume,
            )
        },
    )?;
    if let Some(generation) = outcome.owned_generation {
        spawn_master_reaper(master.clone(), generation);
    }
    Ok(outcome)
}

#[derive(Debug)]
struct CoordinationOutcome {
    reused: bool,
    owned_generation: Option<u64>,
    direct: bool,
}

enum MasterLiveness {
    Live,
    Replace,
    ReclassifyExternal,
    Direct,
}

fn external_master_liveness(socket: &Path) -> Result<MasterLiveness, String> {
    if validated_control_socket_identity(socket)?.is_some() {
        Ok(MasterLiveness::Direct)
    } else {
        Ok(MasterLiveness::Replace)
    }
}

/// Takes over a live control master that the user's own ssh_config created
/// for the same target, so the app rides its authentication instead of
/// paying for one of its own. Returns `Ok(None)` when there is nothing to
/// adopt and the normal per-profile path should run.
fn adopt_user_control_master(
    target: &str,
    config_path: Option<&str>,
    own_socket: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<SshLease>, String> {
    if !transport_preferences().adopt_user_masters {
        return Ok(None);
    }
    // A master this app already runs for the profile wins; the hot reuse
    // path pays no probe.
    if registry_entry_is_ready(own_socket) {
        return Ok(None);
    }
    let Some(user_socket) = configured_user_control_socket(target, config_path) else {
        return Ok(None);
    };
    if user_socket == own_socket {
        return Ok(None);
    }
    let entry = master_entry(target, config_path, &user_socket)?;
    // A master adopted earlier in this run is trusted without a probe; the
    // same tradeoff the owned-master hot path makes.
    if matches!(
        entry.coordination.state.lock().unwrap().lifecycle,
        MasterLifecycle::Ready {
            process: MasterProcess::User,
            needs_probe: false,
        }
    ) {
        reserve_control_master(&entry)?;
        crate::perf_log::record_remote_operation(
            crate::perf_log::RemoteOperation::UserMasterAdoptionReuse,
        );
        return Ok(Some(SshLease {
            master: entry,
            route: LeaseRoute::Multiplexed,
        }));
    }
    if matches!(
        entry.coordination.state.lock().unwrap().lifecycle,
        MasterLifecycle::Closing { .. }
    ) {
        return Ok(None);
    }
    if !user_master_responsive(target, config_path, &user_socket, cancelled) {
        crate::perf_log::record_remote_operation(
            crate::perf_log::RemoteOperation::UserMasterAdoptionFailure,
        );
        abandon_user_master_entry(&user_socket);
        return Ok(None);
    }
    let adopted = {
        let mut state = entry.coordination.state.lock().unwrap();
        match state.lifecycle {
            MasterLifecycle::Idle | MasterLifecycle::Ready { .. } => {
                state.lifecycle = MasterLifecycle::Ready {
                    process: MasterProcess::User,
                    needs_probe: false,
                };
                entry.coordination.changed.notify_all();
                true
            }
            MasterLifecycle::Establishing | MasterLifecycle::Closing { .. } => false,
        }
    };
    if !adopted {
        return Ok(None);
    }
    reserve_control_master(&entry)?;
    crate::perf_log::record_remote_operation(
        crate::perf_log::RemoteOperation::UserMasterAdoptionSuccess,
    );
    Ok(Some(SshLease {
        master: entry,
        route: LeaseRoute::Multiplexed,
    }))
}

fn registry_entry_is_ready(socket: &Path) -> bool {
    let entry = ssh_masters().lock().unwrap().masters.get(socket).cloned();
    entry.is_some_and(|entry| {
        matches!(
            entry.coordination.state.lock().unwrap().lifecycle,
            MasterLifecycle::Ready { .. }
        )
    })
}

/// Drops an adopted entry once nobody holds it, so a dead user master stops
/// steering every later acquire past its own establishment.
fn abandon_user_master_entry(socket: &Path) {
    let mut masters = ssh_masters().lock().unwrap();
    let Some(entry) = masters.masters.get(socket) else {
        return;
    };
    let abandoned = {
        let state = entry.coordination.state.lock().unwrap();
        matches!(
            state.lifecycle,
            MasterLifecycle::Ready {
                process: MasterProcess::User,
                ..
            }
        ) && state.leases == 0
    };
    if abandoned {
        masters.masters.remove(socket);
    }
}

/// The ControlPath the user's own ssh_config would use for this target.
/// `ssh -G` applies Match blocks and expands the `%r`/`%h`/`%p` tokens, so
/// what it prints is the very path an interactive `ssh target` would find.
/// Resolution is cached: the config changes far less often than it is asked.
type ResolvedUserSockets = HashMap<(String, Option<String>), Option<PathBuf>>;

fn configured_user_control_socket(target: &str, config_path: Option<&str>) -> Option<PathBuf> {
    static CACHE: OnceLock<Mutex<ResolvedUserSockets>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    let key = (target.to_owned(), config_path.map(str::to_owned));
    if let Some(cached) = cache.lock().unwrap().get(&key) {
        return cached.clone();
    }
    let resolved = resolve_configured_control_socket(target, config_path);
    cache.lock().unwrap().insert(key, resolved.clone());
    resolved
}

fn resolve_configured_control_socket(target: &str, config_path: Option<&str>) -> Option<PathBuf> {
    let mut command = ssh_base(config_path);
    let output = command.arg("-G").arg(target).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_configured_control_socket(&String::from_utf8(output.stdout).ok()?)
}

fn parse_configured_control_socket(generated: &str) -> Option<PathBuf> {
    let mut master_enabled = false;
    let mut socket = None;
    for line in generated.lines() {
        if let Some(value) = line.strip_prefix("controlmaster ") {
            master_enabled = matches!(value.trim(), "yes" | "auto" | "ask" | "autoask");
        } else if let Some(value) = line.strip_prefix("controlpath ") {
            socket = value
                .split_whitespace()
                .find(|path| *path != "none")
                .map(PathBuf::from);
        }
    }
    socket.filter(|_| master_enabled)
}

/// How recently a borrow probe failed at this socket; a dead user master is
/// not re-probed on every acquire while the window holds.
static USER_MASTER_FAILURES: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();

fn user_master_recently_unresponsive(socket: &Path) -> bool {
    USER_MASTER_FAILURES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .get(socket)
        .is_some_and(|failed| failed.elapsed() < Duration::from_secs(60))
}

fn record_user_master_unresponsive(socket: &Path) {
    USER_MASTER_FAILURES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .insert(socket.to_owned(), Instant::now());
}

/// A user master that answers `-O check` can still sit on a dead TCP path,
/// because the check is answered locally by the mux process. Adoption opens
/// one throwaway session instead, bounded. `PreferredAuthentications=none`
/// makes a socket that cannot be borrowed fail at once rather than silently
/// fall back to a fresh authenticated connection, which is exactly what a
/// Duo user must not pay per probe.
fn user_master_responsive(
    target: &str,
    config_path: Option<&str>,
    socket: &Path,
    cancelled: &dyn Fn() -> bool,
) -> bool {
    if validated_control_socket_identity(socket)
        .ok()
        .flatten()
        .is_none()
    {
        return false;
    }
    if user_master_recently_unresponsive(socket) {
        return false;
    }
    let mut command = ssh_base(config_path);
    command
        .arg("-S")
        .arg(socket)
        .args([
            "-o",
            "PreferredAuthentications=none",
            "-o",
            "RemoteCommand=none",
            "-o",
            "RequestTTY=no",
        ])
        .arg(target)
        .arg("exit 0");
    let responsive =
        run_control_command(command, Duration::from_secs(5), cancelled).unwrap_or(false);
    if !responsive {
        record_user_master_unresponsive(socket);
    }
    responsive
}

fn coordinate_master_state(
    master: &SshMaster,
    cancelled: &dyn Fn() -> bool,
    mut is_live: impl FnMut(&mut MasterProcess, bool) -> Result<MasterLiveness, String>,
    establish: impl FnOnce() -> Result<(MasterProcess, bool), String>,
) -> Result<CoordinationOutcome, String> {
    loop {
        if cancelled() {
            return Err("SSH control-master establishment cancelled".into());
        }
        let mut state = master.coordination.state.lock().unwrap();
        let (mut process, needs_probe, revalidation_generation) = match &state.lifecycle {
            MasterLifecycle::Closing { .. } => {
                return Err("SSH control masters are closing; retry connection setup".into());
            }
            MasterLifecycle::Establishing => {
                let (next, _) = master
                    .coordination
                    .changed
                    .wait_timeout(state, Duration::from_millis(25))
                    .unwrap();
                drop(next);
                continue;
            }
            MasterLifecycle::Idle => {
                // The breaker keeps a target that cannot authenticate from
                // being hammered: each failed establishment is a server-side
                // authentication attempt, which on a Duo-protected host is a
                // push that will time out. A deliberate Reconnect is allowed
                // through once, because the person clicking knows what the
                // counter cannot: the approval was just given, the cable was
                // just replugged. One click is one authentication, so it
                // cannot become the storm the breaker exists to stop.
                let manual_trial = std::mem::take(&mut state.manual_trial);
                if !manual_trial
                    && transport_preferences().retry_breaker
                    && let Some(remaining) = breaker_remaining(&state, Instant::now())
                {
                    return Err(format!(
                        "SSH master retries paused after {} consecutive failures; the next attempt is allowed in {}s. Reconnect tries once now, and one more failed sign-in costs one more approval.",
                        state.establish_failures,
                        remaining.as_secs().max(1)
                    ));
                }
                state.lifecycle = MasterLifecycle::Establishing;
                drop(state);
                break;
            }
            MasterLifecycle::Ready { .. } => {
                let MasterLifecycle::Ready {
                    process,
                    needs_probe,
                } = std::mem::replace(&mut state.lifecycle, MasterLifecycle::Establishing)
                else {
                    unreachable!("ready lifecycle was just matched")
                };
                (process, needs_probe, state.revalidation_generation)
            }
        };
        master.coordination.changed.notify_all();
        drop(state);
        let live = is_live(&mut process, needs_probe);
        let mut state = master.coordination.state.lock().unwrap();
        if matches!(state.lifecycle, MasterLifecycle::Closing { .. }) {
            drop(state);
            dispose_process(master, process);
            finish_closing(master);
            return Err("SSH control masters are closing; retry connection setup".into());
        }
        let revalidation_requested = state.revalidation_generation != revalidation_generation;
        match live {
            Ok(MasterLiveness::Live) if revalidation_requested => {
                state.lifecycle = MasterLifecycle::Ready {
                    process,
                    needs_probe: true,
                };
                master.coordination.changed.notify_all();
                drop(state);
                continue;
            }
            Ok(MasterLiveness::Live) => {
                state.lifecycle = MasterLifecycle::Ready {
                    process,
                    needs_probe: false,
                };
                master.coordination.changed.notify_all();
                return Ok(CoordinationOutcome {
                    reused: true,
                    owned_generation: None,
                    direct: false,
                });
            }
            Ok(MasterLiveness::Replace) => {
                state.generation = state.generation.wrapping_add(1);
                drop(state);
                dispose_process(master, process);
                break;
            }
            Ok(MasterLiveness::ReclassifyExternal) => {
                state.generation = state.generation.wrapping_add(1);
                drop(state);
                dispose_process(master, process);
                let mut state = master.coordination.state.lock().unwrap();
                if matches!(state.lifecycle, MasterLifecycle::Closing { .. }) {
                    state.lifecycle = MasterLifecycle::Closing { in_flight: false };
                    master.coordination.changed.notify_all();
                    return Err("SSH control masters are closing; retry connection setup".into());
                }
                state.lifecycle = MasterLifecycle::Ready {
                    process: MasterProcess::External,
                    needs_probe: true,
                };
                master.coordination.changed.notify_all();
                drop(state);
                continue;
            }
            Ok(MasterLiveness::Direct) => {
                state.lifecycle = MasterLifecycle::Ready {
                    process,
                    needs_probe: true,
                };
                master.coordination.changed.notify_all();
                return Ok(CoordinationOutcome {
                    reused: false,
                    owned_generation: None,
                    direct: true,
                });
            }
            Err(error) => {
                state.lifecycle = MasterLifecycle::Ready {
                    process,
                    needs_probe: needs_probe || revalidation_requested,
                };
                master.coordination.changed.notify_all();
                return Err(error);
            }
        }
    }

    // Authentication and ProxyJump may take seconds. The per-socket state
    // records ownership of this attempt, but no mutex is held while OpenSSH is
    // running; same-socket contenders wait on the condition variable while
    // other sockets proceed independently.
    let established = establish();
    let mut state = master.coordination.state.lock().unwrap();
    if matches!(state.lifecycle, MasterLifecycle::Closing { .. }) {
        drop(state);
        if let Ok((process, _)) = established {
            dispose_process(master, process);
        }
        finish_closing(master);
        return Err("SSH control masters are closing; retry connection setup".into());
    }
    let (process, reused) = match established {
        Ok(value) => value,
        Err(error) => {
            state.lifecycle = MasterLifecycle::Idle;
            // A cancellation is the user walking away, not an authentication
            // failure; it must not count toward the breaker.
            if transport_preferences().retry_breaker && !error.contains("cancelled") {
                state.establish_failures = state.establish_failures.saturating_add(1);
                if state.establish_failures >= BREAKER_FAILURE_THRESHOLD {
                    state.breaker_trips = state.breaker_trips.saturating_add(1);
                    state.breaker_opened = Some(Instant::now());
                }
            }
            master.coordination.changed.notify_all();
            return Err(error);
        }
    };
    state.establish_failures = 0;
    state.breaker_trips = 0;
    state.breaker_opened = None;
    state.generation = state.generation.wrapping_add(1);
    let generation = state.generation;
    let owned_generation = matches!(process, MasterProcess::Owned(_)).then_some(generation);
    state.lifecycle = MasterLifecycle::Ready {
        process,
        needs_probe: false,
    };
    master.coordination.changed.notify_all();
    Ok(CoordinationOutcome {
        reused,
        owned_generation,
        direct: false,
    })
}

fn finish_in_flight(master: &SshMaster) {
    let mut state = master.coordination.state.lock().unwrap();
    match state.lifecycle {
        MasterLifecycle::Establishing => state.lifecycle = MasterLifecycle::Idle,
        MasterLifecycle::Closing { in_flight: true } => {
            state.lifecycle = MasterLifecycle::Closing { in_flight: false };
        }
        _ => {}
    }
    master.coordination.changed.notify_all();
}

fn finish_closing(master: &SshMaster) {
    let mut state = master.coordination.state.lock().unwrap();
    if matches!(
        state.lifecycle,
        MasterLifecycle::Closing { in_flight: true }
    ) {
        state.lifecycle = MasterLifecycle::Closing { in_flight: false };
    }
    master.coordination.changed.notify_all();
}

fn master_is_closing(master: &SshMaster) -> bool {
    matches!(
        master.coordination.state.lock().unwrap().lifecycle,
        MasterLifecycle::Closing { .. }
    )
}

fn reserve_control_master(master: &SshMaster) -> Result<(), String> {
    let mut state = master.coordination.state.lock().unwrap();
    if matches!(state.lifecycle, MasterLifecycle::Closing { .. }) {
        return Err("SSH control masters are closing; retry connection setup".into());
    }
    state.leases = state.leases.saturating_add(1);
    state.idle_generation = state.idle_generation.wrapping_add(1);
    master.coordination.changed.notify_all();
    Ok(())
}

fn release_control_master(master: &SshMaster, idle_timeout: Duration) {
    let idle_generation = {
        let mut state = master.coordination.state.lock().unwrap();
        state.leases = state.leases.saturating_sub(1);
        if state.leases != 0
            || !matches!(
                state.lifecycle,
                MasterLifecycle::Ready {
                    process: MasterProcess::Owned(_),
                    ..
                }
            )
        {
            return;
        }
        state.idle_generation = state.idle_generation.wrapping_add(1);
        let generation = state.idle_generation;
        master.coordination.changed.notify_all();
        generation
    };
    let master = master.clone();
    let _ = thread::Builder::new()
        .name("ssh-master-idle".into())
        .spawn(move || {
            let state = master.coordination.state.lock().unwrap();
            let (mut state, wait) = master
                .coordination
                .changed
                .wait_timeout_while(state, idle_timeout, |state| {
                    !matches!(state.lifecycle, MasterLifecycle::Closing { .. })
                        && state.leases == 0
                        && state.idle_generation == idle_generation
                })
                .unwrap();
            if !wait.timed_out()
                || matches!(state.lifecycle, MasterLifecycle::Closing { .. })
                || state.leases != 0
                || state.idle_generation != idle_generation
            {
                return;
            }
            let lifecycle = std::mem::replace(&mut state.lifecycle, MasterLifecycle::Establishing);
            let process = match lifecycle {
                MasterLifecycle::Ready {
                    process: process @ MasterProcess::Owned(_),
                    ..
                } => process,
                other => {
                    state.lifecycle = other;
                    return;
                }
            };
            state.generation = state.generation.wrapping_add(1);
            master.coordination.changed.notify_all();
            drop(state);
            dispose_process(&master, process);
            finish_in_flight(&master);
        });
}

fn master_command(config_path: Option<&str>, after_resume: bool) -> Command {
    // The first SYN after wake can stall even after a fresh connection would
    // succeed. The supervisor retries immediately, with the usual timeout.
    let mut command = if after_resume {
        super::ssh_with_connect_timeout(config_path, 4)
    } else {
        ssh_base(config_path)
    };
    apply_control_lane_options(&mut command);
    command
}

fn establish_control_master(
    target: &str,
    config_path: Option<&str>,
    socket: &Path,
    cancelled: &dyn Fn() -> bool,
    after_resume: bool,
) -> Result<(MasterProcess, bool), String> {
    let started_at = Instant::now();
    let mut command = master_command(config_path, after_resume);
    // `ControlPersist=no`, overriding any value in the user's ssh_config:
    // `ControlPersist` makes OpenSSH daemonize once the socket is up, so
    // the process spawned here exits immediately while the real master keeps
    // running reparented to init. Every other part of this module treats the
    // owned child as the master — `reap_owned_master` reads `try_wait` as proof
    // the master died and unlinks the socket, and `dispose_process` kills it at
    // shutdown. Under `ControlPersist` that made the app delete the socket of
    // its own live master seconds after connecting: already-multiplexed clients
    // survived on the open connection, so the bridge looked healthy, while any
    // later borrower — the remote-helper install is the one users hit — failed
    // with "OpenSSH control socket disappeared or was replaced". Staying in the
    // foreground makes this module's ownership model true instead of assumed.
    let mut child = command
        .args([
            "-M",
            "-N",
            "-o",
            "ControlMaster=yes",
            "-o",
            "ControlPersist=no",
        ])
        .arg("-S")
        .arg(socket)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let diagnostic = child.stderr.take().map(BridgeStderr::capture);
    loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err("SSH control-master establishment cancelled".into());
        }
        match validated_control_socket_identity(socket) {
            Ok(Some(socket_identity)) => {
                // OpenSSH publishes the socket before the multiplex server is
                // necessarily ready to accept a client. Returning at inode
                // creation lets concurrent bridge launches miss the new
                // master and open redundant TCP connections. The master is
                // usable only after its own control command succeeds.
                match check_control_master(target, config_path, socket, cancelled) {
                    Ok(true) => {
                        crate::perf_log::record_remote_operation(
                            crate::perf_log::RemoteOperation::ControlMasterEstablishmentSuccess,
                        );
                        return Ok((
                            MasterProcess::Owned(OwnedMaster {
                                started_at,
                                child,
                                socket_identity,
                            }),
                            false,
                        ));
                    }
                    Ok(false) | Err(ControlCommandError::TimedOut | ControlCommandError::Io(_)) => {
                    }
                    Err(ControlCommandError::Cancelled) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("SSH control-master establishment cancelled".into());
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.to_string());
            }
        };
        if let Some(status) = status {
            let detail = diagnostic
                .as_ref()
                .and_then(|value| value.diagnostic(Duration::from_millis(300)))
                .unwrap_or_else(|| status.to_string());
            return Err(format!("OpenSSH control master failed: {detail}"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

const CONTROL_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
enum ControlCommandError {
    Cancelled,
    TimedOut,
    Io(String),
}

impl fmt::Display for ControlCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("SSH control operation cancelled"),
            Self::TimedOut => formatter.write_str("SSH control operation timed out"),
            Self::Io(error) => formatter.write_str(error),
        }
    }
}

fn check_control_master(
    target: &str,
    config_path: Option<&str>,
    socket: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, ControlCommandError> {
    crate::perf_log::record_remote_operation(
        crate::perf_log::RemoteOperation::ControlMasterCheckAttempt,
    );
    run_control_command(
        control_master_check_command(target, config_path, socket),
        CONTROL_COMMAND_TIMEOUT,
        cancelled,
    )
}

fn control_master_check_command(target: &str, config_path: Option<&str>, socket: &Path) -> Command {
    let mut command = ssh_base(config_path);
    command
        .arg("-S")
        .arg(socket)
        .args(["-O", "check"])
        .arg(target);
    command
}

fn run_control_command(
    mut command: Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, ControlCommandError> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| ControlCommandError::Io(error.to_string()))?;
    let deadline = Instant::now() + timeout;
    loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ControlCommandError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ControlCommandError::Io(error.to_string()));
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ControlCommandError::TimedOut);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn spawn_master_reaper(master: SshMaster, generation: u64) {
    let _ = thread::Builder::new()
        .name("ssh-master-reaper".into())
        .spawn(move || {
            loop {
                let state = master.coordination.state.lock().unwrap();
                if matches!(state.lifecycle, MasterLifecycle::Closing { .. })
                    || state.generation != generation
                {
                    return;
                }
                if matches!(state.lifecycle, MasterLifecycle::Establishing) {
                    let state = master.coordination.changed.wait(state).unwrap();
                    drop(state);
                    continue;
                }
                if !matches!(
                    state.lifecycle,
                    MasterLifecycle::Ready {
                        process: MasterProcess::Owned(_),
                        ..
                    }
                ) {
                    return;
                }
                let (state, wait) = master
                    .coordination
                    .changed
                    .wait_timeout(state, Duration::from_secs(1))
                    .unwrap();
                drop(state);
                if wait.timed_out() && reap_owned_master_if_finished(&master, generation) {
                    return;
                }
            }
        });
}

fn reap_owned_master_if_finished(master: &SshMaster, generation: u64) -> bool {
    let mut state = master.coordination.state.lock().unwrap();
    if matches!(state.lifecycle, MasterLifecycle::Closing { .. }) || state.generation != generation
    {
        return true;
    }
    let (finished, socket_identity) = match &mut state.lifecycle {
        MasterLifecycle::Ready {
            process: MasterProcess::Owned(owned),
            ..
        } => (
            owned.child.try_wait().is_ok_and(|status| status.is_some()),
            owned.socket_identity,
        ),
        _ => return true,
    };
    if finished {
        // Unlink before publishing Idle: a waiter that sees Idle starts the
        // next master at this same path, and must not find the dead one's
        // socket still there.
        remove_owned_control_socket(master, socket_identity);
        state.lifecycle = MasterLifecycle::Idle;
        state.generation = state.generation.wrapping_add(1);
        master.coordination.changed.notify_all();
    }
    finished
}

fn dispose_process(master: &SshMaster, process: MasterProcess) {
    let MasterProcess::Owned(mut owned) = process else {
        // A socket created by another ADE process is observed but never
        // adopted: app shutdown must not kill or unlink what it does not own.
        return;
    };
    let _ = owned.child.kill();
    let _ = owned.child.wait();
    remove_owned_control_socket(master, owned.socket_identity);
}

fn remove_owned_control_socket(master: &SshMaster, owned_identity: SocketIdentity) {
    if validated_control_socket_identity(&master.socket)
        .ok()
        .flatten()
        == Some(owned_identity)
    {
        let _ = fs::remove_file(&master.socket);
    }
}

fn close_master(master: &SshMaster) {
    let process = {
        let mut state = master.coordination.state.lock().unwrap();
        let in_flight = matches!(state.lifecycle, MasterLifecycle::Establishing);
        let lifecycle =
            std::mem::replace(&mut state.lifecycle, MasterLifecycle::Closing { in_flight });
        state.generation = state.generation.wrapping_add(1);
        master.coordination.changed.notify_all();
        let process = match lifecycle {
            MasterLifecycle::Ready { process, .. } => Some(process),
            MasterLifecycle::Idle | MasterLifecycle::Establishing => None,
            MasterLifecycle::Closing { .. } => return,
        };
        while matches!(
            state.lifecycle,
            MasterLifecycle::Closing { in_flight: true }
        ) {
            state = master.coordination.changed.wait(state).unwrap();
        }
        process
    };
    if let Some(process) = process {
        dispose_process(master, process);
    }
}

/// Discard owned masters that predate the wake. A new connection opened
/// while the probe was running has already replaced the sleeping one.
///
/// After a suspend the master process is still running and still answers
/// `-O check` — that is a local round trip to the socket — but the TCP
/// connection beneath it is dead. A bridge multiplexed over it hangs until
/// the keepalive gives up (`ServerAliveInterval` × `ServerAliveCountMax`),
/// which is the long "Connecting to tmux…" after opening the lid that a
/// restart never shows: quitting kills the master. A resume that already
/// found the link dead pays for the same fresh connection here instead.
/// External masters belong to another process and are left alone.
pub(crate) fn discard_owned_control_masters(resumed_at: Instant) {
    let masters: Vec<_> = ssh_masters()
        .lock()
        .unwrap()
        .masters
        .values()
        .cloned()
        .collect();
    for master in masters {
        discard_owned_master(&master, resumed_at);
    }
}

fn discard_owned_master(master: &SshMaster, resumed_at: Instant) {
    let mut state = master.coordination.state.lock().unwrap();
    if !matches!(
        &state.lifecycle,
        MasterLifecycle::Ready {
            process: MasterProcess::Owned(owned),
            ..
        } if owned.started_at < resumed_at
    ) {
        return;
    }
    let MasterLifecycle::Ready { process, .. } =
        std::mem::replace(&mut state.lifecycle, MasterLifecycle::Establishing)
    else {
        unreachable!("owned ready lifecycle was just matched")
    };
    state.generation = state.generation.wrapping_add(1);
    master.coordination.changed.notify_all();
    drop(state);
    dispose_process(master, process);
    finish_in_flight(master);
}

pub fn close_all_control_masters() {
    let masters: Vec<_> = {
        let mut registry = ssh_masters().lock().unwrap();
        registry.closing = true;
        registry.masters.drain().map(|(_, value)| value).collect()
    };
    for master in masters {
        close_master(&master);
    }
    // The namespace directory is created under `temp_dir()` even when the
    // socket itself ends up under the `/tmp` fallback, so both candidates are
    // removed here. Plain `remove_dir`: only an already-empty namespace goes.
    let namespace = process_socket_namespace();
    let uid = unsafe { libc::geteuid() };
    for root in orphans::orphan_sweep_roots() {
        let _ = fs::remove_dir(root.join(format!("muxflow-{uid}")).join(namespace));
    }
}

#[cfg(test)]
#[path = "control_master/tests.rs"]
mod tests;
