use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager};
use tauri_plugin_shell::{
    process::{CommandChild, CommandEvent},
    ShellExt,
};

pub(crate) const CONNECTIVITY_DIAGNOSTICS_JSON_ENV: &str = "SWARMCRAFT_CONNECTIVITY_DIAGNOSTICS_JSON";
const MAX_RUNTIME_DIAGNOSTIC_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CONNECTIVITY_BYTES: u64 = 128 * 1024;
const STOP_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Never share a snapshot filename across daemon generations or Desktop
/// sessions. Only the owned daemon receives this private path.
struct ConnectivitySnapshot {
    path: PathBuf,
}

impl ConnectivitySnapshot {
    fn new() -> Result<Self, String> {
        let directory = std::env::temp_dir().join(format!(
            "swarmcraft-connectivity-{}-{}",
            std::process::id(),
            hex::encode(swarm_core::random_nonce())
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory).map_err(|_| "Cannot create private connectivity snapshot directory")?;
        Ok(Self { path: directory.join("connectivity.json") })
    }
}

impl Drop for ConnectivitySnapshot {
    fn drop(&mut self) {
        // Remove only this generation's known file and empty directory.
        let _ = fs::remove_file(&self.path);
        if let Some(parent) = self.path.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

struct OwnedChild<T> {
    generation: u64,
    child: T,
    world: Option<String>,
    snapshot: Option<ConnectivitySnapshot>,
    observation_lost: bool,
}

struct SlotState<T> {
    next_generation: u64,
    owned: Option<OwnedChild<T>>,
    // The shell plugin consumes the handle when sending kill. Keep the
    // generation fenced until its actual termination event, even on error.
    stopping: Option<(u64, Option<ConnectivitySnapshot>)>,
}

impl<T> Default for SlotState<T> {
    fn default() -> Self {
        Self { next_generation: 0, owned: None, stopping: None }
    }
}

impl<T> SlotState<T> {
    fn existing_pid(&self, pid: impl FnOnce(&T) -> u32) -> Option<u32> {
        self.owned.as_ref().map(|owned| pid(&owned.child))
    }

    fn existing_pid_for_world(&self, world: Option<&str>, pid: impl FnOnce(&T) -> u32) -> Result<Option<u32>, String> {
        if self.stopping.is_some() {
            return Err("Previous Desktop-owned process termination is not confirmed. Retry after it exits.".into());
        }
        match &self.owned {
            Some(owned) if owned.observation_lost => Err("Desktop-owned process observation was lost; stop it safely before restarting.".into()),
            Some(owned) if owned.world.as_deref() != world => Err(
                "Another Desktop-owned process is running for a different world. Stop it safely before switching worlds."
                    .into(),
            ),
            Some(owned) => Ok(Some(pid(&owned.child))),
            None => Ok(None),
        }
    }

    fn insert(&mut self, child: T, world: Option<String>, snapshot: Option<ConnectivitySnapshot>) -> u64 {
        debug_assert!(self.owned.is_none() && self.stopping.is_none());
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.owned = Some(OwnedChild { generation, child, world, snapshot, observation_lost: false });
        generation
    }

    fn clear_if_generation(&mut self, generation: u64) -> bool {
        if self.owned.as_ref().is_some_and(|owned| owned.generation == generation) {
            self.owned.take();
            true
        } else if self.stopping.as_ref().is_some_and(|(pending, _)| *pending == generation) {
            self.stopping.take();
            true
        } else {
            false
        }
    }

    fn begin_stop(&mut self) -> Option<(u64, T)> {
        let owned = self.owned.take()?;
        self.stopping = Some((owned.generation, owned.snapshot));
        Some((owned.generation, owned.child))
    }

    fn lose_observation(&mut self, generation: u64) {
        if let Some(owned) = self.owned.as_mut().filter(|owned| owned.generation == generation) {
            owned.observation_lost = true;
        }
    }

    fn snapshot_path(&self) -> Option<&Path> {
        let owned = self.owned.as_ref()?;
        if owned.observation_lost {
            return None;
        }
        owned.snapshot.as_ref().map(|snapshot| snapshot.path.as_path())
    }
}

#[derive(Clone, Default)]
struct ProcessSlot {
    state: Arc<Mutex<SlotState<CommandChild>>>,
    changed: Arc<Condvar>,
}

#[derive(Clone)]
struct RuntimeDiagnostic {
    current: PathBuf,
    rotated: PathBuf,
}

#[derive(Default)]
struct SpawnOptions {
    diagnostic: Option<RuntimeDiagnostic>,
    world: Option<String>,
    publish_connectivity: bool,
}

pub struct RuntimeProcesses {
    daemon: ProcessSlot,
    host: ProcessSlot,
    presence: ProcessSlot,
}

impl Default for RuntimeProcesses {
    fn default() -> Self {
        Self { daemon: ProcessSlot::default(), host: ProcessSlot::default(), presence: ProcessSlot::default() }
    }
}

impl RuntimeProcesses {
    pub fn ensure_daemon_running(&self, app: &AppHandle, listen: String) -> Result<u32, String> {
        spawn(
            app,
            "swarmcraft",
            vec!["daemon".into(), "--listen".into(), listen],
            &self.daemon,
            "Replication daemon",
            SpawnOptions { publish_connectivity: true, ..Default::default() },
        )
    }

    pub fn start_daemon(&self, app: &AppHandle, listen: String) -> Result<u32, String> {
        self.ensure_daemon_running(app, listen)
    }

    pub fn stop_daemon(&self) -> Result<(), String> {
        stop(&self.daemon, "Replication daemon")
    }

    pub async fn stop_daemon_confirmed(&self) -> Result<(), String> {
        let slot = self.daemon.clone();
        tauri::async_runtime::spawn_blocking(move || stop(&slot, "Replication daemon"))
            .await
            .map_err(|_| "Replication daemon stop task failed")?
    }

    /// Read only the current owned generation, never a default CLI snapshot
    /// or a previous generation's file. Recheck after an asynchronous read.
    pub fn current_connectivity_snapshot(&self) -> Result<PathBuf, String> {
        let guard = self.daemon.state.lock().map_err(|_| "Desktop networking process state is unavailable")?;
        guard
            .snapshot_path()
            .map(Path::to_path_buf)
            .ok_or_else(|| "Desktop-owned networking is not confirmed running".into())
    }

    pub fn require_current_connectivity_snapshot(&self, path: &Path) -> Result<(), String> {
        if self.current_connectivity_snapshot()? != path {
            return Err("Networking generation changed; retry with the current daemon".into());
        }
        Ok(())
    }

    /// Last local node path observation only, not a game-route or authority proof.
    pub fn support_path_class(&self) -> crate::support_diagnostics::PathClass {
        use crate::support_diagnostics::{classify_path, PathClass};
        self.connectivity_diagnostics_json().map_or(PathClass::Unavailable, |json| classify_path(json.as_bytes()))
    }

    pub fn connectivity_diagnostics_json(&self) -> Result<String, String> {
        let path = self.current_connectivity_snapshot()?;
        let json = read_connectivity_snapshot(&path)?;
        self.require_current_connectivity_snapshot(&path)?;
        Ok(json)
    }

    pub fn start_presence_service(
        &self,
        app: &AppHandle,
        listen: String,
        locators: Vec<String>,
    ) -> Result<u32, String> {
        let mut args = vec!["discovery-serve".into(), "--presence-only".into(), format!("--listen={listen}")];
        for locator in locators {
            args.push(format!("--bootstrap={locator}"));
        }
        spawn(app, "swarmcraft-runtime", args, &self.presence, "Presence service", SpawnOptions::default())
    }

    pub fn presence_service_pid(&self) -> Result<Option<u32>, String> {
        let guard = self.presence.state.lock().map_err(|_| "Desktop presence process state is unavailable")?;
        guard.existing_pid_for_world(None, CommandChild::pid)
    }

    pub fn stop_presence_service(&self) -> Result<(), String> {
        stop(&self.presence, "Presence service")
    }

    pub fn start_managed_host(&self, app: &AppHandle, world: String) -> Result<u32, String> {
        let diagnostic = runtime_diagnostic(app, &world)?;
        spawn(
            app,
            "swarmcraft-runtime",
            vec!["launch".into(), world.clone()],
            &self.host,
            "Managed authority host",
            SpawnOptions { diagnostic: Some(diagnostic), world: Some(world), ..Default::default() },
        )
    }

    /// A direct solo host cannot be adopted by the daemon's authenticated
    /// Fabric IPC registry just because another peer joined the world. Do
    /// not silently run a second host or claim a new signed route while the
    /// old Desktop-owned process is still alive.
    pub fn current_direct_host_pid(&self) -> Result<Option<u32>, String> {
        let guard = self.host.state.lock().map_err(|_| "Desktop managed-host process state is unavailable")?;
        Ok(guard.existing_pid(CommandChild::pid))
    }

    pub fn runtime_diagnostics_reference(&self, app: &AppHandle, world: &str) -> Result<String, String> {
        let diagnostic = runtime_diagnostic(app, world)?;
        serde_json::to_string(&serde_json::json!({
            "world": world,
            "current": diagnostic.current,
            "rotated": diagnostic.rotated,
            "currentExists": diagnostic.current.is_file(),
            "rotatedExists": diagnostic.rotated.is_file(),
            "maxBytesPerFile": MAX_RUNTIME_DIAGNOSTIC_BYTES,
            "retainedFiles": 2,
        }))
        .map_err(|error| error.to_string())
    }
}

impl Drop for RuntimeProcesses {
    fn drop(&mut self) {
        let _ = self.stop_presence_service();
        let _ = self.stop_daemon();
    }
}

fn spawn(
    app: &AppHandle,
    sidecar: &str,
    arguments: Vec<String>,
    slot: &ProcessSlot,
    label: &str,
    options: SpawnOptions,
) -> Result<u32, String> {
    let SpawnOptions { diagnostic, world, publish_connectivity } = options;
    let mut guard = slot.state.lock().map_err(|_| format!("{label} process state is poisoned"))?;
    if let Some(pid) = guard.existing_pid_for_world(world.as_deref(), CommandChild::pid)? {
        return Ok(pid);
    }

    let snapshot = if publish_connectivity { Some(ConnectivitySnapshot::new()?) } else { None };
    let mut command = app.shell().sidecar(sidecar).map_err(|error| error.to_string())?.args(arguments);
    if let Some(snapshot) = &snapshot {
        command = command.env(CONNECTIVITY_DIAGNOSTICS_JSON_ENV, &snapshot.path);
    }
    let (mut events, child) = command.spawn().map_err(|error| error.to_string())?;
    let pid = child.pid();
    let generation = guard.insert(child, world, snapshot);
    drop(guard);

    if let Some(diagnostic) = diagnostic.as_ref() {
        let _ = append_runtime_diagnostic(diagnostic, "process", format!("started pid={pid}\n").as_bytes());
    }

    let slot = slot.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                CommandEvent::Stdout(bytes) => {
                    if let Some(diagnostic) = diagnostic.as_ref() {
                        let _ = append_runtime_diagnostic(diagnostic, "stdout", &bytes);
                    }
                }
                CommandEvent::Stderr(bytes) => {
                    if let Some(diagnostic) = diagnostic.as_ref() {
                        let _ = append_runtime_diagnostic(diagnostic, "stderr", &bytes);
                    }
                }
                CommandEvent::Terminated(_) => {
                    if let Some(diagnostic) = diagnostic.as_ref() {
                        let _ = append_runtime_diagnostic(diagnostic, "process", b"terminated\n");
                    }
                    if let Ok(mut state) = slot.state.lock() {
                        state.clear_if_generation(generation);
                        slot.changed.notify_all();
                    }
                    return;
                }
                _ => {}
            }
        }
        // A closed event channel is not evidence of process termination.
        if let Ok(mut state) = slot.state.lock() {
            state.lose_observation(generation);
        }
    });
    Ok(pid)
}

fn stop(slot: &ProcessSlot, label: &str) -> Result<(), String> {
    let (generation, child) = slot
        .state
        .lock()
        .map_err(|_| format!("{label} process state is poisoned"))?
        .begin_stop()
        .ok_or_else(|| format!("{label} is not owned by this Desktop process or termination is already pending"))?;
    // On failure, do NOT clear the generation. The actual termination
    // notification is the only safe release of the ownership fence.
    child.kill().map_err(|_| format!("{label} stop signal failed; termination is unconfirmed"))?;
    let guard = slot.state.lock().map_err(|_| format!("{label} process state is poisoned"))?;
    let (guard, _) = slot
        .changed
        .wait_timeout_while(guard, STOP_CONFIRMATION_TIMEOUT, |state| {
            state.stopping.as_ref().is_some_and(|(pending, _)| *pending == generation)
        })
        .map_err(|_| format!("{label} process state is poisoned"))?;
    if guard.stopping.as_ref().is_some_and(|(pending, _)| *pending == generation) {
        return Err(format!("{label} termination is unconfirmed; restart is blocked until it exits"));
    }
    Ok(())
}

fn read_connectivity_snapshot(path: &Path) -> Result<String, String> {
    let unavailable = || "Current daemon connectivity diagnostics are not available".to_owned();
    let meta = fs::symlink_metadata(path).map_err(|_| unavailable())?;
    if !meta.is_file() || meta.len() > MAX_CONNECTIVITY_BYTES {
        return Err(unavailable());
    }
    let file = fs::File::open(path).map_err(|_| unavailable())?;
    let mut bytes = Vec::new();
    file.take(MAX_CONNECTIVITY_BYTES + 1).read_to_end(&mut bytes).map_err(|_| unavailable())?;
    if bytes.len() as u64 > MAX_CONNECTIVITY_BYTES {
        return Err(unavailable());
    }
    String::from_utf8(bytes).map_err(|_| unavailable())
}

fn runtime_diagnostic(app: &AppHandle, world: &str) -> Result<RuntimeDiagnostic, String> {
    let key = sanitize_world_key(world)?;
    let root = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("cannot resolve Desktop application data directory: {error}"))?
        .join("runtime-diagnostics");
    fs::create_dir_all(&root)
        .map_err(|error| format!("cannot create runtime diagnostics directory {}: {error}", root.display()))?;
    Ok(RuntimeDiagnostic { current: root.join(format!("{key}.log")), rotated: root.join(format!("{key}.log.1")) })
}

fn sanitize_world_key(world: &str) -> Result<String, String> {
    let value = world.trim();
    if value.is_empty() {
        return Err("World ID is required for runtime diagnostics".into());
    }
    // Canonical `WorldId` strings have a colon, which is forbidden in a
    // Windows filename. Validate the complete ID and write its canonical
    // 64-hex value to a portable, world-scoped diagnostic filename.
    if value.starts_with("scworld:") {
        let parsed: swarm_protocol::WorldId = value.parse().map_err(|_| "Invalid world ID for runtime diagnostics")?;
        return Ok(format!("scworld_{}", hex::encode(parsed.0)));
    }
    if value.len() > 128 {
        return Err("World ID is too long for runtime diagnostics".into());
    }
    if !value.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')) {
        return Err("World ID contains characters that are unsafe for a diagnostics filename".into());
    }
    Ok(value.to_owned())
}

fn append_runtime_diagnostic(diagnostic: &RuntimeDiagnostic, stream: &str, bytes: &[u8]) -> Result<(), String> {
    let redacted = redact_runtime_output(bytes);
    if redacted.is_empty() {
        return Ok(());
    }
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let entry = format!("[{timestamp}] [{stream}] {redacted}");
    rotate_runtime_diagnostic_if_needed(diagnostic, entry.len() as u64)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&diagnostic.current)
        .map_err(|error| format!("cannot open runtime diagnostics {}: {error}", diagnostic.current.display()))?;
    file.write_all(entry.as_bytes())
        .map_err(|error| format!("cannot append runtime diagnostics {}: {error}", diagnostic.current.display()))?;
    if !entry.ends_with('\n') {
        file.write_all(b"\n").map_err(|error| format!("cannot terminate runtime diagnostics line: {error}"))?;
    }
    Ok(())
}

fn rotate_runtime_diagnostic_if_needed(diagnostic: &RuntimeDiagnostic, incoming: u64) -> Result<(), String> {
    let existing = fs::metadata(&diagnostic.current).map(|metadata| metadata.len()).unwrap_or(0);
    if existing == 0 || existing.saturating_add(incoming) <= MAX_RUNTIME_DIAGNOSTIC_BYTES {
        return Ok(());
    }
    if diagnostic.rotated.exists() {
        fs::remove_file(&diagnostic.rotated).map_err(|error| {
            format!("cannot remove old runtime diagnostics {}: {error}", diagnostic.rotated.display())
        })?;
    }
    fs::rename(&diagnostic.current, &diagnostic.rotated).map_err(|error| {
        format!(
            "cannot rotate runtime diagnostics {} -> {}: {error}",
            diagnostic.current.display(),
            diagnostic.rotated.display()
        )
    })?;
    Ok(())
}

fn redact_runtime_output(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut output = String::new();
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let sensitive = lower.contains("swarmcraft_ipc_token")
            || lower.contains("authorization:")
            || lower.contains("authorization=")
            || lower.contains("bearer ")
            || lower.contains("ipc_token=")
            || lower.contains("ipc-token=");
        if sensitive {
            output.push_str("[REDACTED]");
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    output
}

#[cfg(test)]
mod tests {
    use super::{
        read_connectivity_snapshot, redact_runtime_output, sanitize_world_key, ConnectivitySnapshot, SlotState,
    };

    #[test]
    fn existing_owned_process_is_idempotent() {
        let mut state = SlotState::default();
        let generation = state.insert(41_u32, None, None);

        assert_eq!(state.existing_pid(|pid| *pid), Some(41));
        assert_eq!(generation, 1);
        assert_eq!(state.next_generation, 1, "idempotent lookup must not reserve another process generation");
    }

    #[test]
    fn stale_termination_cannot_clear_newer_owned_process() {
        let mut state = SlotState::default();
        let old_generation = state.insert(10_u32, None, None);
        assert_eq!(state.begin_stop(), Some((old_generation, 10)));
        assert!(state.existing_pid_for_world(None, |pid| *pid).is_err());
        assert!(state.clear_if_generation(old_generation));
        let new_generation = state.insert(20_u32, None, None);

        assert!(!state.clear_if_generation(old_generation));
        assert_eq!(state.existing_pid(|pid| *pid), Some(20));
        assert!(state.clear_if_generation(new_generation));
        assert_eq!(state.existing_pid(|pid| *pid), None);
    }

    #[test]
    fn a_direct_solo_host_pid_cannot_be_reused_for_another_world() {
        let mut state = SlotState::default();
        let first_generation = state.insert(41_u32, Some("scworld:first".into()), None);
        assert_eq!(state.existing_pid_for_world(Some("scworld:first"), |pid| *pid).unwrap(), Some(41));
        assert!(state.existing_pid_for_world(Some("scworld:second"), |pid| *pid).is_err());
        assert!(state.existing_pid_for_world(None, |pid| *pid).is_err());
        assert!(state.clear_if_generation(first_generation));
        assert_eq!(state.existing_pid_for_world(Some("scworld:second"), |pid| *pid).unwrap(), None);
    }

    #[test]
    fn stop_path_has_no_handle_for_external_processes() {
        let mut state = SlotState::<u32>::default();
        assert_eq!(state.begin_stop(), None, "an unrelated daemon must never appear as Desktop-owned");
    }

    #[test]
    fn stopped_or_restarted_daemon_never_reuses_previous_snapshot() {
        let mut state = SlotState::default();
        let first = ConnectivitySnapshot::new().unwrap();
        let old = first.path.clone();
        let generation = state.insert(41_u32, None, Some(first));
        assert!(read_connectivity_snapshot(&old).is_err(), "spawn is not publication");
        std::fs::write(&old, br#"{"state":"direct_reachable"}"#).unwrap();
        assert!(read_connectivity_snapshot(state.snapshot_path().unwrap()).is_ok());
        assert_eq!(state.begin_stop(), Some((generation, 41)));
        assert!(state.snapshot_path().is_none());
        // A late writer can still write its old private path while kill is pending.
        std::fs::write(&old, br#"{"state":"relay_connected"}"#).unwrap();
        assert!(state.existing_pid_for_world(None, |pid| *pid).is_err());
        assert!(state.clear_if_generation(generation));
        assert!(!old.exists());
        let second = ConnectivitySnapshot::new().unwrap();
        let new = second.path.clone();
        assert_ne!(old, new);
        let next_generation = state.insert(42_u32, None, Some(second));
        assert!(!state.clear_if_generation(generation));
        assert!(read_connectivity_snapshot(state.snapshot_path().unwrap()).is_err());
        std::fs::write(&new, br#"{"state":"nat_status_unknown"}"#).unwrap();
        assert_eq!(
            read_connectivity_snapshot(state.snapshot_path().unwrap()).unwrap(),
            r#"{"state":"nat_status_unknown"}"#
        );
        assert!(state.clear_if_generation(next_generation), "unexpected exit retires snapshot");
        assert!(state.snapshot_path().is_none());
        assert!(!new.exists());
    }

    #[test]
    fn observation_loss_denies_snapshot_and_restart_without_releasing_ownership() {
        let mut state = SlotState::default();
        let snapshot = ConnectivitySnapshot::new().unwrap();
        let generation = state.insert(44_u32, None, Some(snapshot));
        state.lose_observation(generation.wrapping_sub(1));
        assert!(state.snapshot_path().is_some());
        state.lose_observation(generation);
        assert!(state.snapshot_path().is_none());
        assert!(state.existing_pid_for_world(None, |pid| *pid).is_err());
        assert_eq!(state.existing_pid(|pid| *pid), Some(44));
        assert_eq!(state.begin_stop(), Some((generation, 44)));
        assert!(state.existing_pid_for_world(None, |pid| *pid).is_err());
    }

    #[test]
    fn runtime_diagnostics_filename_is_world_scoped_and_path_safe() {
        assert_eq!(sanitize_world_key("abcd-1234").unwrap(), "abcd-1234");
        let canonical = format!("scworld:{}", "ab".repeat(32));
        assert_eq!(sanitize_world_key(&canonical).unwrap(), format!("scworld_{}", "ab".repeat(32)));
        assert!(sanitize_world_key("scworld:short").is_err());
        assert!(sanitize_world_key("scworld:../traverse").is_err());
        assert!(sanitize_world_key(&"a".repeat(129)).is_err());
        assert!(sanitize_world_key("../escape").is_err());
        assert!(sanitize_world_key("world/other").is_err());
    }

    #[test]
    fn runtime_diagnostics_redact_controller_credentials() {
        let output = redact_runtime_output(
            b"normal line\nSWARMCRAFT_IPC_TOKEN=super-secret\nAuthorization: Bearer secret\nipc_token=secret\n",
        );
        assert!(output.contains("normal line"));
        assert!(!output.contains("super-secret"));
        assert!(!output.contains("Bearer secret"));
        assert!(!output.contains("ipc_token=secret"));
        assert_eq!(output.matches("[REDACTED]").count(), 3);
    }
}
