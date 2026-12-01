#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod canonical_commands;
mod canonical_world_commands;
mod catalog_commands;
mod curseforge;
mod desktop_play_route;
mod directory_commands;
mod friend_commands;
mod game_route_commands;
mod hosting_contribution_commands;
mod import_picker;
mod launcher_commands;
mod modrinth_commands;
mod runtime;
mod runtime_commands;
mod support_diagnostics;
mod transfer_commands;

use canonical_commands::canonicalize_modpack;
use canonical_world_commands::create_canonical_world;
use catalog_commands::{fabric_loader_versions, minecraft_versions, validate_fabric_selection};
use curseforge::{
    curseforge_download, curseforge_project, curseforge_provider_status, curseforge_resolve, curseforge_search,
    curseforge_versions,
};
use directory_commands::{directory_dismiss_report, directory_hide, directory_policy, directory_report, world_listing};
use friend_commands::{
    friend_add, friend_presence_mode, friend_probe, friend_remove, friend_service_start, friend_service_status,
    friend_service_stop, friend_settings, friend_share_presence,
};
use import_picker::pick_import_folder;
use launcher_commands::{
    curseforge_resolve_project, discovery_resolve, discovery_search, inspect_mod_artifact, modrinth_resolve_project,
    provider_staging_dir,
};
use modrinth_commands::{modrinth_download, modrinth_project, modrinth_resolve, modrinth_search, modrinth_versions};
use runtime::RuntimeProcesses;
use runtime_commands::{ensure_daemon_running, runtime_diagnostics, start_daemon, stop_daemon, stop_host};
use support_diagnostics::{
    support_clear_history, support_history, support_preview, support_recording, support_save, SupportPreviewCache,
};
use tauri::{AppHandle, State};
use tauri_plugin_shell::ShellExt;
use transfer_commands::{
    automatic_transfer_supported, manual_transfer_step, start_automatic_transfer, transfer_progress, transfer_supported,
};

async fn run_cli(app: &AppHandle, arguments: Vec<String>) -> Result<String, String> {
    run_cli_with_connectivity(app, arguments, None).await
}

async fn run_cli_with_connectivity(
    app: &AppHandle,
    arguments: Vec<String>,
    snapshot: Option<&std::path::Path>,
) -> Result<String, String> {
    let mut command = app.shell().sidecar("swarmcraft").map_err(|error| error.to_string())?.args(arguments);
    if let Some(snapshot) = snapshot {
        command = command.env(runtime::CONNECTIVITY_DIAGNOSTICS_JSON_ENV, snapshot);
    }
    let output = command.output().await.map_err(|error| error.to_string())?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if error.is_empty() { "SwarmCraft CLI command failed".into() } else { error });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn run_runtime_cli(app: &AppHandle, arguments: Vec<String>) -> Result<String, String> {
    let output = app
        .shell()
        .sidecar("swarmcraft-runtime")
        .map_err(|error| error.to_string())?
        .args(arguments)
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if error.is_empty() { "SwarmCraft runtime command failed".into() } else { error });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn run_import_cli(app: &AppHandle, arguments: Vec<String>) -> Result<String, String> {
    let output = app
        .shell()
        .sidecar("swarmcraft-import")
        .map_err(|error| error.to_string())?
        .args(arguments)
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if error.is_empty() { "SwarmCraft world import failed".into() } else { error });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn require_value(value: String, label: &str) -> Result<String, String> {
    let value = value.trim().to_owned();
    if value.is_empty() {
        Err(format!("{label} is required"))
    } else {
        Ok(value)
    }
}

#[tauri::command]
async fn initialize_node(app: AppHandle) -> Result<String, String> {
    run_cli(&app, vec!["init".into()]).await
}

#[tauri::command]
async fn node_identity(app: AppHandle) -> Result<String, String> {
    run_cli(&app, vec!["identity".into()]).await
}

#[tauri::command]
async fn list_worlds(app: AppHandle) -> Result<String, String> {
    run_cli(&app, vec!["world".into(), "list".into()]).await
}

#[tauri::command(rename_all = "camelCase")]
async fn create_world(
    app: AppHandle,
    name: String,
    minecraft: String,
    fabric_loader: String,
    compatibility: String,
    visibility: String,
    region: Option<String>,
    language: Option<String>,
) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::CreateWorld, None);
    let result = async {
        let name = require_value(name, "World name")?;
        let minecraft = require_value(minecraft, "Minecraft version")?;
        let fabric_loader = require_value(fabric_loader, "Fabric loader version")?;
        let compatibility = require_value(compatibility, "Compatibility profile")?;
        let visibility = require_value(visibility, "Visibility")?;
        validate_fabric_selection(minecraft.clone(), fabric_loader.clone()).await.map_err(|error| error.to_string())?;
        let mut args = vec![
            "world".into(),
            "create".into(),
            "--name".into(),
            name,
            "--minecraft".into(),
            minecraft,
            "--fabric-loader".into(),
            fabric_loader,
            "--compatibility".into(),
            compatibility,
            "--visibility".into(),
            visibility,
        ];
        if let Some(region) = region {
            args.push(format!("--region={region}"));
        }
        if let Some(language) = language {
            args.push(format!("--language={language}"));
        }
        run_cli(&app, args).await
    }
    .await;
    history.finish(&result);
    result
}

fn import_arguments(
    source: String,
    name: String,
    minecraft: String,
    fabric_loader: String,
    visibility: String,
    server_mods: Vec<String>,
    no_server_mods: bool,
) -> Result<Vec<String>, String> {
    let source = require_value(source, "Minecraft world folder")?;
    let name = require_value(name, "World name")?;
    let minecraft = require_value(minecraft, "Minecraft version")?;
    let fabric_loader = require_value(fabric_loader, "Fabric loader version")?;
    let visibility = require_value(visibility, "Visibility")?;
    let mut arguments = vec![
        "--source".into(),
        source,
        "--name".into(),
        name,
        "--minecraft".into(),
        minecraft,
        "--fabric-loader".into(),
        fabric_loader,
        "--visibility".into(),
        visibility,
    ];
    for jar in server_mods.into_iter().map(|value| value.trim().to_owned()).filter(|value| !value.is_empty()) {
        arguments.push("--server-mod".into());
        arguments.push(jar);
    }
    if no_server_mods {
        arguments.push("--no-server-mods".into());
    }
    Ok(arguments)
}

#[tauri::command(rename_all = "camelCase")]
async fn preview_import_world(
    app: AppHandle,
    source: String,
    name: String,
    minecraft: String,
    fabric_loader: String,
    visibility: String,
    server_mods: Vec<String>,
    no_server_mods: bool,
) -> Result<String, String> {
    let mut arguments =
        import_arguments(source, name, minecraft, fabric_loader, visibility, server_mods, no_server_mods)?;
    arguments.push("--preview".into());
    run_import_cli(&app, arguments).await
}

#[tauri::command(rename_all = "camelCase")]
#[allow(clippy::too_many_arguments)] // Preserve the explicit flat IPC contract shared by both renderers.
async fn import_world(
    app: AppHandle,
    source: String,
    name: String,
    minecraft: String,
    fabric_loader: String,
    visibility: String,
    server_mods: Vec<String>,
    no_server_mods: bool,
    expected_compatibility: Option<String>,
) -> Result<String, String> {
    let mut history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::ImportWorld, None);
    let result = async {
        let fingerprint = expected_compatibility
            .filter(|value| {
                value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or_else(|| "Check the import before committing".to_string())?;
        let mut arguments =
            import_arguments(source, name, minecraft, fabric_loader, visibility, server_mods, no_server_mods)?;
        arguments.extend(["--expected-compatibility".into(), fingerprint]);
        run_import_cli(&app, arguments).await
    }
    .await;
    if let Ok(raw) = &result {
        // The native import returns structured JSON. Only read the typed
        // world identity; never store the remainder of the receipt.
        if raw.len() <= 256 * 1024 {
            if let Ok(receipt) = serde_json::from_str::<serde_json::Value>(raw) {
                if let Some(id) = receipt.get("world_id").and_then(|value| value.as_str()) {
                    history.associate_created_world(id);
                }
            }
        }
    }
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn join_world(app: AppHandle, invite: String, host_candidate: Option<bool>) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::JoinRequest, None);
    let result = async {
        let invite = require_value(invite, "Invite")?;
        let mut args = vec!["world".into(), "join".into(), invite];
        if host_candidate == Some(true) {
            args.push("--host-candidate".into());
        }
        run_cli(&app, args).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn leave_world(app: AppHandle, world: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::LeaveRequest, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        run_cli(&app, vec!["world".into(), "leave".into(), world]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn create_invite(
    app: AppHandle,
    processes: State<'_, RuntimeProcesses>,
    world: String,
    expires_minutes: u64,
    bootstrap_addrs: Vec<String>,
) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::CreateInvite, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        let mut arguments = vec![
            "invite".into(),
            "create".into(),
            world,
            "--expires-minutes".into(),
            expires_minutes.max(1).to_string(),
        ];
        let manual: Vec<_> = bootstrap_addrs.into_iter().map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()).collect();
        // Automatic bootstrap must come from the current owned daemon, not a
        // default or previous-generation file. Explicit manual overrides are
        // still validated by the CLI and do not require a running daemon.
        let snapshot = if manual.is_empty() {
            Some(processes.current_connectivity_snapshot()?)
        } else {
            None
        };
        for address in manual {
            arguments.push("--bootstrap".into());
            arguments.push(address);
        }
        let result = run_cli_with_connectivity(&app, arguments, snapshot.as_deref()).await?;
        if let Some(snapshot) = snapshot {
            processes.require_current_connectivity_snapshot(&snapshot)
                .map_err(|_| "Invitation creation may have completed, but networking changed. Retry after checking current connectivity.")?;
        }
        Ok(result)
    }
    .await;
    history.finish(&result);
    result
}

fn validate_invite_token(value: String) -> Result<String, String> {
    let value = value.trim().to_owned();
    let Some(payload) = value.strip_prefix("scinvite:") else {
        return Err("Paste a complete signed invitation.".into());
    };
    if payload.is_empty()
        || payload.len() % 2 != 0
        || value.len() > 32 * 1024
        || !payload.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("Paste a valid signed invitation.".into());
    }
    Ok(value)
}

#[tauri::command]
async fn inspect_invite(app: AppHandle, invite: String) -> Result<String, String> {
    let invite = validate_invite_token(invite)?;
    run_cli(&app, vec!["invite".into(), "inspect".into(), invite, "--json".into()])
        .await
        .map_err(|_| "Could not verify the signed invitation. Check the complete token.".into())
}

#[tauri::command(rename_all = "camelCase")]
async fn revoke_invite(
    app: AppHandle,
    world: String,
    invite: String,
    invite_id: String,
    confirm_revocation: bool,
) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::RevokeInvite, Some(&world));
    let result = async {
    if !confirm_revocation {
        return Err("Explicitly confirm revocation of this signed grant.".into());
    }
    let invite = validate_invite_token(invite)?;
    let world = hosting_contribution_commands::validate_world_id(&world)?;
    let invite_id: swarm_protocol::Hash32 =
        invite_id.parse().map_err(|_| "A verified invite ID is required".to_string())?;
    run_cli(&app, vec!["invite".into(), "revoke".into(), invite,
        "--expected-world".into(), world.to_string(), "--expected-invite-id".into(), invite_id.to_string(), "--json".into()]).await
        .map_err(|error| {
            if error.contains("membership transition is durably prepared") {
                "A membership decision is already prepared. Resolve it before revoking this grant.".into()
            } else {
                "Could not confirm revocation. Check that this device is the current issuer; inspect the grant before retrying.".into()
            }
        })
    }.await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn world_status(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_cli(&app, vec!["world".into(), "status".into(), world]).await
}

#[tauri::command]
async fn host_readiness(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_cli(&app, vec!["world".into(), "host-readiness".into(), world, "--json".into()]).await
}

/// Selecting a world binds (or preserves) its durable per-world LOCAL TCP
/// gateway in the running daemon. Selection never constitutes authority or
/// permission to connect: the read-only status command proves that separately.
#[tauri::command]
async fn game_route_select(app: AppHandle, world: String) -> Result<String, String> {
    let world = hosting_contribution_commands::validate_world_id(&world)?;
    run_cli(&app, vec!["world".into(), "game-route-select".into(), world.to_string()]).await
}

/// The native CLI asks the *live* authenticated daemon to perform a new,
/// nonce-bound signed route proof. A missing daemon or failed proof never
/// falls back to migration-status, discovery or a configured game endpoint.
#[tauri::command]
async fn game_route_status(app: AppHandle, world: String) -> Result<game_route_commands::GameRouteStatusReply, String> {
    let world = hosting_contribution_commands::validate_world_id(&world)?;
    let output =
        run_cli(&app, vec!["world".into(), "game-route-status".into(), world.to_string(), "--json".into()]).await?;
    game_route_commands::decode_current_game_route_status(&output, world)
}

/// Advisory client checklist, not a route grant or launcher process invocation.
#[tauri::command(rename_all = "camelCase")]
async fn client_profile(app: AppHandle, world: String, mods_dir: Option<String>) -> Result<String, String> {
    let world = hosting_contribution_commands::validate_world_id(&world)?;
    let mut args = vec!["client-profile".into(), world.to_string()];
    if let Some(dir) = mods_dir.filter(|value| !value.is_empty()) {
        if !std::path::Path::new(&dir).is_absolute() {
            return Err("Select an absolute path to your client mods folder".into());
        }
        args.push("--mods-dir".into());
        args.push(dir);
    }
    run_runtime_cli(&app, args).await.map_err(|_| "Signed client profile could not be checked".into())
}

#[tauri::command]
async fn hosting_contribution_get(
    app: AppHandle,
    world: String,
) -> Result<hosting_contribution_commands::HostingContributionReadinessReply, String> {
    let world = hosting_contribution_commands::validate_world_id(&world)?;
    let raw =
        run_cli(&app, vec!["world".into(), "hosting".into(), "status".into(), world.to_string(), "--json".into()])
            .await?;
    hosting_contribution_commands::decode_readiness(&raw, world)
}

/// A local preference update is not a signed authority grant or a completed
/// safe stop. All persistence and memory checks occur in the real Rust CLI.
#[tauri::command(rename_all = "camelCase")]
async fn hosting_contribution_set(
    app: AppHandle,
    world: String,
    heap_mib: u64,
    cpu_millicores: Option<u64>,
) -> Result<hosting_contribution_commands::HostingContributionReadinessReply, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::HostingPreference,
        Some(&world),
    );
    let result = async {
        let world = hosting_contribution_commands::validate_world_id(&world)?;
        hosting_contribution_commands::validate_heap_mib(heap_mib)?;
        hosting_contribution_commands::validate_cpu_millicores(heap_mib, cpu_millicores)?;
        let mut args = vec![
            "world".into(),
            "hosting".into(),
            "set".into(),
            world.to_string(),
            "--heap-mib".into(),
            heap_mib.to_string(),
            "--json".into(),
        ];
        if let Some(cpu) = cpu_millicores {
            args.extend(["--cpu-millicores".into(), cpu.to_string()]);
        }
        let raw = run_cli(&app, args).await?;
        let report = hosting_contribution_commands::decode_readiness(&raw, world)?;
        if report.selected_heap_mib != heap_mib
            || report.consented != (heap_mib != 0)
            || report.consent_revision.is_none()
            || cpu_millicores.is_some_and(|cpu| report.selected_cpu_millicores != (cpu != 0).then_some(cpu))
        {
            return Err("Local hosting preference was not confirmed; refresh status".into());
        }
        Ok(report)
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn world_mods_status(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_cli(&app, vec!["world".into(), "mods-status".into(), world, "--json".into()]).await
}

#[tauri::command]
async fn world_mods_acquire(app: AppHandle, world: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::ModAcquire, Some(&world));
    let result = async {
        let world = hosting_contribution_commands::validate_world_id(&world)?;
        run_runtime_cli(&app, vec!["acquire-mods".into(), world.to_string()])
            .await
            .map_err(|_| "Cannot acquire mods for this signed world profile. Verify the world and retry.".into())
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn world_mods_add(app: AppHandle, world: String, jar_path: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::ModAdd, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        let jar_path = require_value(jar_path, "Required mod JAR path")?;
        run_cli(&app, vec!["world".into(), "mods-add".into(), world, jar_path]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn world_mods_remove(app: AppHandle, world: String, mod_id: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::ModRemove, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        let mod_id = require_value(mod_id, "Mod ID")?;
        run_cli(&app, vec!["world".into(), "mods-remove".into(), world, mod_id]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn open_world_mods_folder(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    let raw = run_cli(&app, vec!["world".into(), "mods-path".into(), world]).await?;
    let path = require_value(raw, "Server mods folder")?;

    #[cfg(target_os = "windows")]
    let mut command = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "linux")]
    let mut command = std::process::Command::new("xdg-open");

    command.arg(&path).spawn().map_err(|error| format!("Could not open server mods folder: {error}"))?;
    Ok(path)
}

#[tauri::command]
async fn world_compatibility(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_cli(&app, vec!["world".into(), "compatibility".into(), world]).await
}

#[tauri::command]
async fn world_conflicts(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_cli(&app, vec!["world".into(), "conflicts".into(), world]).await
}

#[tauri::command]
async fn set_background_seeding(app: AppHandle, world: String, enabled: bool) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::ReplicaPreference,
        Some(&world),
    );
    let result = async {
        let world = require_value(world, "World ID")?;
        run_cli(&app, vec!["world".into(), "seed".into(), world, enabled.to_string()]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn world_peers(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_cli(&app, vec!["peers".into(), world]).await
}

#[tauri::command]
async fn verify_world(app: AppHandle, world: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::VerifyReplica, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        run_cli(&app, vec!["world".into(), "verify".into(), world]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn export_world(app: AppHandle, world: String, destination: String) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::ExportCheckpoint,
        Some(&world),
    );
    let result = async {
        let world = require_value(world, "World ID")?;
        let destination = require_value(destination, "Export destination")?;
        run_cli(&app, vec!["world".into(), "export".into(), world, destination]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn recover_world(app: AppHandle, world: String, snapshot: u64, destination: String) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::RecoverCheckpoint,
        Some(&world),
    );
    let result = async {
        let world = require_value(world, "World ID")?;
        let destination = require_value(destination, "Recovery destination")?;
        run_cli(&app, vec!["world".into(), "recover".into(), world, snapshot.to_string(), destination]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn recovery_review(app: AppHandle, world: String) -> Result<String, String> {
    let world = hosting_contribution_commands::validate_world_id(&world)?;
    run_cli(&app, vec!["world".into(), "recovery-review".into(), world.to_string()]).await
}

fn append_conflict_ack(args: &mut Vec<String>, acknowledged_conflicts: Option<String>) -> Result<(), String> {
    if let Some(digest) = acknowledged_conflicts {
        let digest: swarm_protocol::Hash32 =
            digest.parse().map_err(|_| "Invalid reviewed conflict digest".to_string())?;
        args.extend(["--acknowledge-conflicts".into(), digest.to_string()]);
    }
    Ok(())
}

#[tauri::command(rename_all = "camelCase")]
async fn recovery_export(
    app: AppHandle,
    world: String,
    checkpoint: String,
    acknowledged_conflicts: Option<String>,
    destination: String,
) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::ExportCheckpoint,
        Some(&world),
    );
    let result = async {
        let world = hosting_contribution_commands::validate_world_id(&world)?;
        let checkpoint: swarm_protocol::Hash32 =
            checkpoint.parse().map_err(|_| "Invalid checkpoint hash".to_string())?;
        let destination = require_value(destination, "New export destination")?;
        let mut args = vec![
            "world".into(),
            "recovery-export".into(),
            world.to_string(),
            "--checkpoint".into(),
            checkpoint.to_string(),
            "--destination".into(),
            destination,
        ];
        append_conflict_ack(&mut args, acknowledged_conflicts)?;
        run_cli(&app, args).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn conflict_export(
    app: AppHandle,
    world: String,
    branch: String,
    acknowledged_conflicts: String,
    evidence_only: bool,
    destination: String,
) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::ExportConflict,
        Some(&world),
    );
    let result = async {
        let world = hosting_contribution_commands::validate_world_id(&world)?;
        let branch: swarm_protocol::Hash32 = branch.parse().map_err(|_| "Invalid branch hash".to_string())?;
        let destination = require_value(destination, "New export destination")?;
        let mut args = vec![
            "world".into(),
            "conflict-export".into(),
            world.to_string(),
            "--branch".into(),
            branch.to_string(),
            "--destination".into(),
            destination,
        ];
        append_conflict_ack(&mut args, Some(acknowledged_conflicts))?;
        if evidence_only {
            args.push("--evidence-only".into());
        }
        run_cli(&app, args).await
    }
    .await;
    history.finish(&result);
    result
}

/// A recovered copy is a new private identity, never a membership or
/// authority change to the original world. Pin the exact selected checkpoint.
#[tauri::command(rename_all = "camelCase")]
async fn recover_copy(
    app: AppHandle,
    world: String,
    checkpoint: String,
    confirm_new_identity: bool,
    acknowledged_conflicts: Option<String>,
) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::RecoveryCopy, Some(&world));
    let result = async {
        if !confirm_new_identity {
            return Err("Confirm that recovery creates a separate world identity.".into());
        }
        let world = hosting_contribution_commands::validate_world_id(&world)?;
        let checkpoint: swarm_protocol::Hash32 =
            checkpoint.parse().map_err(|_| "A valid checkpoint manifest hash is required".to_string())?;
        let mut args = vec![
            "world".into(),
            "recover-copy".into(),
            world.to_string(),
            "--checkpoint".into(),
            checkpoint.to_string(),
            "--confirm-new-identity".into(),
            "--json".into(),
        ];
        append_conflict_ack(&mut args, acknowledged_conflicts)?;
        run_cli(&app, args).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn migration_capabilities(app: AppHandle) -> String {
    let mut supported = Vec::new();
    if run_cli(&app, vec!["world".into(), "migration-status".into(), "--help".into()]).await.is_ok() {
        supported.push("status");
    }
    if transfer_supported(&app).await {
        supported.push("transfer");
        if automatic_transfer_supported(&app).await {
            supported.push("automatic-transfer");
        }
    }
    if run_cli(&app, vec!["world".into(), "wake".into(), "--help".into()]).await.is_ok() {
        supported.push("wake");
    }
    supported.join(",")
}

#[tauri::command]
async fn migration_status(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_cli(&app, vec!["world".into(), "migration-status".into(), world, "--json".into()]).await
}

#[tauri::command]
async fn wake_world(app: AppHandle, world: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::WakeRequest, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        run_cli(&app, vec!["world".into(), "wake".into(), world]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command(rename_all = "camelCase")]
async fn configure_world_runtime(
    app: AppHandle,
    world: String,
    java: String,
    server_jar: String,
    mod_jar: String,
    accept_eula: bool,
    game_endpoint: Option<String>,
) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::ConfigureRuntime,
        Some(&world),
    );
    let result = async {
        let world = require_value(world, "World ID")?;
        let java = require_value(java, "Java executable")?;
        let server_jar = require_value(server_jar, "Fabric server jar")?;
        let mod_jar = require_value(mod_jar, "SwarmCraft mod jar")?;
        if !accept_eula {
            return Err("Minecraft server EULA acceptance is required before runtime setup".into());
        }

        let mut arguments = vec![
            "world".into(),
            "runtime-configure".into(),
            world,
            "--java".into(),
            java,
            "--server-jar".into(),
            server_jar,
            "--mod-jar".into(),
            mod_jar,
            "--accept-eula".into(),
        ];
        if let Some(endpoint) = game_endpoint.map(|value| value.trim().to_owned()).filter(|value| !value.is_empty()) {
            arguments.push("--game-endpoint".into());
            arguments.push(endpoint);
        }
        run_cli(&app, arguments).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn runtime_status(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_runtime_cli(&app, vec!["status".into(), world]).await
}

#[tauri::command]
async fn runtime_plan(app: AppHandle, world: String) -> Result<String, String> {
    let world = require_value(world, "World ID")?;
    run_runtime_cli(&app, vec!["plan".into(), world]).await
}

#[tauri::command(rename_all = "camelCase")]
async fn runtime_install(app: AppHandle, world: String, accept_eula: bool) -> Result<String, String> {
    let history = crate::support_diagnostics::ActionGuard::begin(
        crate::support_diagnostics::Action::InstallRuntime,
        Some(&world),
    );
    let result = async {
        let world = require_value(world, "World ID")?;
        let mut arguments = vec!["install".into(), world];
        if accept_eula {
            arguments.push("--accept-eula".into());
        }
        run_runtime_cli(&app, arguments).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn runtime_repair(app: AppHandle, world: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::RepairRuntime, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        run_runtime_cli(&app, vec!["repair".into(), world]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn runtime_verify(app: AppHandle, world: String) -> Result<String, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::VerifyRuntime, Some(&world));
    let result = async {
        let world = require_value(world, "World ID")?;
        run_runtime_cli(&app, vec!["verify".into(), world]).await
    }
    .await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn runtime_launch(
    app: AppHandle,
    processes: State<'_, RuntimeProcesses>,
    world: String,
) -> Result<Option<u32>, String> {
    let history =
        crate::support_diagnostics::ActionGuard::begin(crate::support_diagnostics::Action::Play, Some(&world));
    let result = async {
    let world_id = hosting_contribution_commands::validate_world_id(&world)?;
    let world = world_id.to_string();
    // This dispatch is based on the signed canonical membership, not a
    // cached migration phase or the UI's claim that the world is single-user.
    let play_mode = desktop_play_route::current_play_route_mode(world_id)?;
    processes.ensure_daemon_running(&app, "/ip4/0.0.0.0/udp/0/quic-v1".into())?;
    if play_mode == desktop_play_route::PlayRouteMode::DaemonSignedMultiplayer {
        if processes.current_direct_host_pid()?.is_some() {
            return Err(
                "A Desktop-owned direct Minecraft server is still running. Stop it safely and wait for its checkpoint before using the daemon-owned signed multiplayer route."
                    .into(),
            );
        }
        // A second, standalone `swarmcraft-runtime launch` process has no
        // daemon-owned live Fabric IPC registry. It must NEVER host a
        // multiplayer world while the daemon tries to sign fresh routes.
        // The existing supervisor starts an eligible consenting authority
        // through its live registry after quorum/fence checks. Player-only
        // clients also take this branch but can never launch a JVM.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut selected = false;
        while std::time::Instant::now() < deadline {
            if !selected {
                selected = run_cli(&app, vec!["world".into(), "game-route-select".into(), world.clone()]).await.is_ok();
            }
            if selected {
                // No migration Ready, configured game_endpoint or old GUI
                // proof may complete Play. A newly verified signed route is
                // required, exact-world and bounded by Tauri's Rust decoder.
                if let Ok(status) = game_route_status(app.clone(), world.clone()).await {
                    if status.route_verified && status.state == "verified" {
                        return Ok(None); // Daemon owns the Java process; not a fake host PID.
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(750)).await;
        }
        return Err(
            "No fresh authenticated multiplayer Minecraft route. Verify connected quorum, hosting consent, the daemon-owned Fabric runtime and current checkpoint; direct server launch was not attempted."
                .into(),
        );
    }
    // Preserve original direct local Play ONLY for an unambiguous signed
    // solo world. Solo mode never advertises a quorum-backed game route.
    // The daemon startup above can cross a membership/epoch transition.
    // Recheck before spawning a standalone JVM rather than reusing the
    // earlier classification to bypass the newly accepted quorum boundary.
    if desktop_play_route::current_play_route_mode(world_id)? != desktop_play_route::PlayRouteMode::SoloDirect {
        return Err(
            "World membership or authority changed during Play. Retry through the signed multiplayer route.".into()
        );
    }
    let pid = processes.start_managed_host(&app, world.clone())?;
    for _ in 0..160 {
        match run_cli(&app, vec!["world".into(), "migration-status".into(), world.clone(), "--json".into()]).await {
            Ok(raw) => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let phase = value.get("phase").and_then(|v| v.as_str()).unwrap_or_default();
                    let ready = value.get("runtime_ready").and_then(|v| v.as_bool()).unwrap_or(false);
                    if phase == "ready" && ready {
                        return Ok(Some(pid));
                    }
                    if matches!(phase, "failed" | "blocked") {
                        let detail = value
                            .get("failure_reason")
                            .and_then(|v| v.as_str())
                            .unwrap_or("shared runtime launch was blocked");
                        return Err(detail.to_owned());
                    }
                }
            }
            Err(error) => return Err(error),
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Err("Minecraft did not reach the shared runtime ready state before the launch timeout".into())
    }.await;
    history.finish(&result);
    result
}

#[tauri::command]
async fn connectivity_diagnostics(processes: State<'_, RuntimeProcesses>) -> Result<String, String> {
    processes.connectivity_diagnostics_json()
}

/// Compatibility entrypoint for the legacy Desktop Play / Host button.
/// Its runtime configuration has already been persisted by the frontend;
/// critically, it must share the signed Play dispatcher rather than spawning
/// a second `swarmcraft-host` JVM for an already-multiplayer world.
#[tauri::command(rename_all = "camelCase")]
async fn host_world(
    app: AppHandle,
    processes: State<'_, RuntimeProcesses>,
    world: String,
    java: String,
    server_jar: String,
    mod_jar: String,
    accept_eula: bool,
) -> Result<Option<u32>, String> {
    let world = hosting_contribution_commands::validate_world_id(&world)?.to_string();
    if java.trim().is_empty() || server_jar.trim().is_empty() || mod_jar.trim().is_empty() {
        return Err("Java, Fabric server jar, and SwarmCraft mod jar are required".into());
    }
    if !accept_eula {
        return Err("Minecraft server EULA acceptance is required before hosting".into());
    }
    runtime_launch(app, processes, world).await
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(RuntimeProcesses::default())
        .manage(SupportPreviewCache::default())
        .invoke_handler(tauri::generate_handler![
            initialize_node,
            node_identity,
            list_worlds,
            minecraft_versions,
            fabric_loader_versions,
            validate_fabric_selection,
            create_world,
            pick_import_folder,
            preview_import_world,
            import_world,
            join_world,
            leave_world,
            create_invite,
            inspect_invite,
            revoke_invite,
            world_status,
            host_readiness,
            game_route_select,
            game_route_status,
            client_profile,
            hosting_contribution_get,
            hosting_contribution_set,
            world_mods_status,
            world_mods_acquire,
            world_mods_add,
            world_mods_remove,
            open_world_mods_folder,
            world_compatibility,
            world_conflicts,
            set_background_seeding,
            world_peers,
            verify_world,
            export_world,
            recover_world,
            recover_copy,
            recovery_review,
            recovery_export,
            conflict_export,
            migration_capabilities,
            migration_status,
            manual_transfer_step,
            start_automatic_transfer,
            transfer_progress,
            wake_world,
            configure_world_runtime,
            runtime_status,
            runtime_plan,
            runtime_install,
            runtime_repair,
            runtime_verify,
            runtime_launch,
            runtime_diagnostics,
            connectivity_diagnostics,
            support_history,
            support_recording,
            support_clear_history,
            support_preview,
            support_save,
            canonicalize_modpack,
            create_canonical_world,
            modrinth_search,
            modrinth_project,
            modrinth_versions,
            modrinth_resolve,
            modrinth_resolve_project,
            modrinth_download,
            curseforge_provider_status,
            curseforge_search,
            curseforge_project,
            curseforge_versions,
            curseforge_resolve,
            curseforge_resolve_project,
            curseforge_download,
            provider_staging_dir,
            inspect_mod_artifact,
            discovery_search,
            discovery_resolve,
            directory_policy,
            directory_hide,
            directory_report,
            directory_dismiss_report,
            world_listing,
            friend_settings,
            friend_add,
            friend_remove,
            friend_share_presence,
            friend_presence_mode,
            friend_probe,
            friend_service_status,
            friend_service_start,
            friend_service_stop,
            ensure_daemon_running,
            start_daemon,
            stop_daemon,
            stop_host,
            host_world
        ])
        .run(tauri::generate_context!())
        .expect("failed to run SwarmCraft desktop application");
}
