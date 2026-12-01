import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import {
  connectivityFromStatus,
  createBackendAdapter,
  MIGRATION_PHASES,
  normalizeConnectivityDiagnostics,
  normalizeMigrationState,
} from '../src/backend-adapter.js';

const srcRoot = new URL('../src/', import.meta.url);
const desktopRoot = new URL('../', import.meta.url);

async function text(name) {
  return readFile(new URL(name, srcRoot), 'utf8');
}

async function desktopText(name) {
  return readFile(new URL(name, desktopRoot), 'utf8');
}

test('runtime configuration is persisted before legacy Play dispatch', async () => {
  const calls = [];
  const backend = createBackendAdapter(async (command, payload) => {
    calls.push({ command, payload });
    if (command === 'configure_world_runtime') return 'configured';
    if (command === 'host_world') return 4242;
    return 'ok';
  });

  const payload = {
    world: 'scworld:test',
    java: 'java',
    serverJar: '/server.jar',
    modJar: '/mod.jar',
    acceptEula: true,
  };
  const pid = await backend.hostWorld(payload);

  assert.equal(pid, 4242);
  assert.deepEqual(calls.map(({ command }) => command), ['configure_world_runtime', 'host_world']);
  assert.deepEqual(calls[0].payload, { ...payload, gameEndpoint: null });
});

test('failed runtime persistence never silently proceeds as failover-ready', async () => {
  const calls = [];
  const backend = createBackendAdapter(async (command) => {
    calls.push(command);
    if (command === 'configure_world_runtime') throw new Error('runtime config write failed');
    return 4242;
  });

  await assert.rejects(
    backend.hostWorld({
      world: 'scworld:test',
      java: 'java',
      serverJar: '/server.jar',
      modJar: '/mod.jar',
      acceptEula: true,
    }),
    /hosting was not started and automatic takeover is not prepared/i,
  );
  assert.deepEqual(calls, ['configure_world_runtime']);
});

test('legacy Play dispatch uses the same safe native runtime launcher and never advertises a fake multiplayer PID', async () => {
  const native = await desktopText('src-tauri/src/main.rs');
  const legacy = native.match(/async fn host_world\(([\s\S]*?)\n\}/)?.[1] || '';
  assert.match(legacy, /runtime_launch\(app, processes, world\)\.await/);
  assert.doesNotMatch(legacy, /start_host\(|swarmcraft-host/);
  const app = await text('app.js');
  assert.match(app, /pid == null\s*\? 'Fresh signed Minecraft route verified/);
  assert.match(app, /pid == null\s*\? 'Authenticated Minecraft route verified/);
  assert.match(app, /if \(selectedWorldId !== requestedWorld\) return;/);
  const typedBridge = await desktopText('frontend/src/lib/native-bridge.ts');
  assert.match(typedBridge, /host_world: \{[^\n]+result: number \| null/);
});

test('startup automatically initializes the node and ensures the daemon before loading worlds', async () => {
  const app = await text('app.js');
  const startup = app.match(/async function startup\(\) \{([\s\S]*?)\n\}/)?.[1] || '';
  assert.match(startup, /backend\.initializeNode\(\)/);
  assert.match(startup, /ensureNetworkingService\(\{ quiet: true \}\)/);
  assert.match(startup, /refreshWorlds\(\)/);
  assert.ok(startup.indexOf('backend.initializeNode()') < startup.indexOf('ensureNetworkingService({ quiet: true })'));
  assert.ok(startup.indexOf('ensureNetworkingService({ quiet: true })') < startup.indexOf('refreshWorlds()'));
  assert.match(app, /startup\(\)\.catch/);
});

test('daemon ownership is idempotent and stale termination cannot clear a newer child', async () => {
  const runtime = await desktopText('src-tauri/src/runtime.rs');
  assert.match(runtime, /if let Some\(pid\) = guard\.existing_pid_for_world\(world\.as_deref\(\), CommandChild::pid\)\? \{\s*return Ok\(pid\);/);
  assert.match(runtime, /a_direct_solo_host_pid_cannot_be_reused_for_another_world/);
  assert.match(runtime, /clear_if_generation\(generation\)/);
  assert.match(runtime, /stale_termination_cannot_clear_newer_owned_process/);
  assert.match(runtime, /existing_owned_process_is_idempotent/);
});

test('Desktop stop path cannot target an unrelated external daemon', async () => {
  const runtime = await desktopText('src-tauri/src/runtime.rs');
  assert.match(runtime, /is not owned by this Desktop process/);
  assert.match(runtime, /stop_path_has_no_handle_for_external_processes/);
  assert.doesNotMatch(runtime, /pkill|taskkill|killall/);
});

test('structured connectivity JSON maps to player-facing labels without treating unknown NAT as offline', () => {
  const expectations = new Map([
    ['nat_status_unknown', 'Checking connectivity'],
    ['direct_reachable', 'Direct connection'],
    ['hole_punched', 'Direct connection established'],
    ['relay_connected', 'Connected through relay'],
    ['relay_required', 'Relay needed'],
    ['private_unreachable', 'Connection needs attention'],
    ['bootstrap_unavailable', 'Discovery unavailable'],
    ['no_viable_path', 'Could not reach other peers'],
  ]);
  for (const [state, label] of expectations) {
    assert.equal(normalizeConnectivityDiagnostics({ state }).label, label);
  }
  const unknown = normalizeConnectivityDiagnostics({ state: 'nat_status_unknown', nat_status: 'unknown' });
  assert.notEqual(unknown.label.toLowerCase(), 'offline');
  assert.match(unknown.diagnosticDetail, /NAT: unknown/);
  const direct = normalizeConnectivityDiagnostics({
    state: 'direct_reachable',
    nat_status: 'public',
    local_addresses: ['/ip4/0.0.0.0/udp/4000/quic-v1'],
    observed_public_address: '/ip4/1.2.3.4/udp/4000/quic-v1',
    selected_relay: '/dns4/relay.example/udp/4001/quic-v1/p2p/relay',
    last_failure: 'earlier direct dial timeout',
    recent_failures: [{ kind: 'direct_dial_failed', peer: 'peer-a', address: null, detail: 'timeout' }],
  });
  assert.equal(direct.label, 'Direct connection');
  assert.match(direct.diagnosticDetail, /NAT: public/);
  assert.match(direct.diagnosticDetail, /Local addresses: \/ip4\/0\.0\.0\.0/);
  assert.match(direct.diagnosticDetail, /Observed public address: \/ip4\/1\.2\.3\.4/);
  assert.match(direct.diagnosticDetail, /Recent failures: direct dial failed: timeout: peer peer-a/);
  assert.doesNotMatch(direct.diagnosticDetail, /\[object Object\]/);
  assert.equal(connectivityFromStatus({ Connectivity: 'Direct' }).label, 'Checking connectivity');
});

test('connectivity adapter requires machine-readable JSON', async () => {
  const calls = [];
  const backend = createBackendAdapter(async (command) => {
    calls.push(command);
    return JSON.stringify({ state: 'relay_connected', nat_status: 'private', local_addresses: ['/ip4/1.2.3.4/udp/1/quic-v1'] });
  });
  const state = await backend.connectivityDiagnostics();
  assert.equal(state.label, 'Connected through relay');
  assert.match(state.diagnosticDetail, /NAT: private/);
  assert.deepEqual(calls, ['connectivity_diagnostics']);
});

test('blocked migration due to missing runtime config is actionable and distinct from failed', async () => {
  const blocked = normalizeMigrationState({ phase: 'blocked', failure_reason: 'runtime config missing' });
  assert.equal(blocked.label, 'Action required');
  assert.equal(blocked.failed, false);
  assert.equal(blocked.blocked, true);
  assert.equal(blocked.action, 'runtime-setup');
  assert.equal(blocked.detail, 'This device needs Minecraft runtime setup before it can take over hosting.');

  const failed = normalizeMigrationState({ phase: 'failed', failure_reason: 'launch crashed' });
  assert.equal(failed.failed, true);
  assert.equal(failed.label, 'Migration failed');

  const app = await text('app.js');
  assert.match(app, /migrationRuntimeSetup/);
  assert.match(app, /Set up Minecraft runtime/);
  assert.match(app, /showRuntimeValidation/);
});

test('stale migration requests cannot overwrite the newly selected world', async () => {
  const app = await text('app.js');
  assert.match(app, /const requestGeneration = \+\+migrationRequestGeneration/);
  assert.match(app, /selectedWorldId === requestedWorldId && requestGeneration === migrationRequestGeneration/);
  assert.match(app, /migrationRequestGeneration \+= 1/);
});

test('manual transfer remains unavailable without one safe backend orchestration command', async () => {
  const calls = [];
  const backend = createBackendAdapter(async (command, payload) => {
    calls.push([command, payload]);
    if (command === 'migration_capabilities') return 'status,wake';
    if (command === 'migration_status') {
      return JSON.stringify({ phase: 'waiting_for_authority', runtime_ready: false, game_endpoint: null });
    }
    return 'ok';
  });
  assert.deepEqual(backend.migration.capabilities, { status: false, transfer: false, automaticTransfer: false, wake: false });
  await backend.listWorlds();
  assert.deepEqual(backend.migration.capabilities, { status: true, transfer: false, automaticTransfer: false, wake: true });
  const state = await backend.migration.readState('scworld:test');
  assert.equal(state.phase, 'waiting_for_authority');
  await backend.migration.wakeWorld('scworld:test');
  await assert.rejects(backend.migration.transferAuthority('scworld:test'), /not available in this build/i);
  assert.deepEqual(calls.map(([command]) => command), ['migration_capabilities', 'list_worlds', 'migration_status', 'wake_world']);
});

test('migration state translates migration-core phases into launcher phases', () => {
  for (const phase of MIGRATION_PHASES) {
    const state = normalizeMigrationState({ phase });
    assert.equal(state.phase, phase);
    assert.equal(state.available, true);
  }
  assert.equal(normalizeMigrationState({ phase: 'waiting_for_authority' }).phase, 'preparing-successor');
  assert.equal(normalizeMigrationState({ phase: 'launching_runtime' }).phase, 'starting-minecraft');
  assert.equal(normalizeMigrationState({ phase: 'verifying_fabric' }).phase, 'waiting-for-host');
  assert.equal(normalizeMigrationState({ phase: 'checkpointing' }).phase, 'saving-world');
  assert.equal(normalizeMigrationState({ phase: 'awaiting_transfer_acceptance' }).phase, 'transferring-authority');
  assert.equal(normalizeMigrationState({ phase: 'sleeping' }).available, false);
  const ready = normalizeMigrationState({ phase: 'ready', runtime_ready: true, game_endpoint: '127.0.0.1:25565' });
  assert.equal(ready.detail, 'The last local runtime report reached Ready; current server availability and Minecraft client access are unverified.');
  assert.equal(ready.progress, 100);
  assert.equal(ready.runtimeReady, true);
  assert.equal(ready.gameEndpoint, '127.0.0.1:25565');
  const reportedReadyButNotRunning = normalizeMigrationState({ phase: 'ready', runtime_ready: false });
  assert.equal(reportedReadyButNotRunning.label, 'Server readiness unverified');
  assert.equal(reportedReadyButNotRunning.progress, 0);
  assert.equal(reportedReadyButNotRunning.runtimeReady, false);
  const forgedReady = normalizeMigrationState({
    phase: 'ready',
    runtime_ready: true,
    game_endpoint: 'evil.example:25565',
    detail: 'Verified automatic Minecraft reconnection to evil.example:25565',
    message: 'All connected',
  });
  assert.equal(forgedReady.detail, ready.detail);
  assert.doesNotMatch(forgedReady.detail, /evil\.example|verified automatic/i);
  const unknown = normalizeMigrationState({ phase: 'elected-but-maybe-ready' });
  assert.equal(unknown.available, false);
  assert.equal(unknown.phase, null);
});

test('Tauri bridge exposes runtime persistence, daemon ensure, and structured connectivity commands', async () => {
  const main = await desktopText('src-tauri/src/main.rs');
  const runtimeCommands = await desktopText('src-tauri/src/runtime_commands.rs');
  assert.match(main, /async fn configure_world_runtime/);
  assert.match(main, /"runtime-configure"\.into\(\)/);
  assert.match(main, /"--accept-eula"\.into\(\)/);
  assert.match(main, /async fn connectivity_diagnostics/);
  const diagnostics = main.slice(main.indexOf('async fn connectivity_diagnostics'), main.indexOf('/// Compatibility entrypoint'));
  assert.match(diagnostics, /processes\.connectivity_diagnostics_json\(\)/);
  assert.doesNotMatch(diagnostics, /run_cli/, 'Do not bypass the owned daemon generation with a CLI fallback');
  const invite = main.slice(main.indexOf('async fn create_invite('), main.indexOf('fn validate_invite_token'));
  assert.match(invite, /processes\.current_connectivity_snapshot\(\)/);
  assert.match(invite, /processes\.require_current_connectivity_snapshot\(&snapshot\)/);
  assert.match(runtimeCommands, /pub fn ensure_daemon_running/);
});

test('launcher markup keeps critical flow and accessibility anchors', async () => {
  const html = await text('index.html');
  for (const id of [
    'createForm', 'joinForm', 'playWorld', 'inviteWorld', 'seedOn', 'seedOff', 'verifyWorld',
    'sleepWorld', 'transferHost', 'wakeWorld', 'diagnosticsView', 'leaveDialog', 'inviteDialog',
  ]) {
    assert.match(html, new RegExp(`id=["']${id}["']`), `missing #${id}`);
  }
  assert.doesNotMatch(html, />Sleep world/);
  assert.match(html, /does not itself create a durable sleeping migration state/);
  assert.match(html, /aria-live="polite"/);
  assert.match(html, /<label for="createName">/);
  assert.match(html, /<label for="joinInvite">/);
});

test('frontend source and Tauri config preserve the global bridge contract', async () => {
  const app = await text('app.js');
  const tauri = JSON.parse(await readFile(new URL('../src-tauri/tauri.conf.json', import.meta.url), 'utf8'));
  assert.match(app, /window\.__TAURI__\?\.core\?\.invoke/);
  assert.match(app, /document\.hidden/);
  assert.match(app, /setInterval\(refreshVisibleMigration, MIGRATION_REFRESH_MS\)/);
  // Keep the failed read bound to the requested world so a stale or absent
  // status cannot be shown as the selected world's verified successor.
  assert.match(app, /renderMigration\(\{ world_id: requestedWorldId, phase: 'status_unavailable', detail: `Could not read host migration state:/);
  assert.match(app, /Automatic networking service could not start/);
  assert.equal(tauri.app.withGlobalTauri, true);
});


test('authoritative host readiness is visible in the normal selected-world journey', async () => {
  const app = await text('app.js');
  const html = await text('index.html');
  assert.match(html, /id="hostReadinessPanel"/);
  assert.match(html, /Can I turn off this PC\?/);
  assert.match(app, /backend\.hostReadiness\(requestedWorldId\)/);
  assert.match(app, /Safe to shut down this PC/);
  assert.match(app, /Keep this PC on/);
  assert.match(app, /Wait before shutting down/);
  assert.match(app, /World will go offline/);
  assert.match(app, /Host handoff unavailable/);
});

test('normal Play is intercepted by the managed runtime wizard rather than requiring manual JAR hunting', async () => {
  const adapter = await text('backend-adapter.js');
  const wizard = await text('runtime-wizard.js');
  assert.match(adapter, /registerRuntimeWizard\(adapter\)/);
  assert.match(wizard, /event\.target\.closest\?\.\('#playWorld'\)/);
  assert.match(wizard, /backend\.runtime\.status\(world\.id\)/);
  assert.match(wizard, /backend\.runtime\.install\(world\.id/);
  assert.match(wizard, /backend\.runtime\.verify\(world\.id\)/);
  assert.match(wizard, /backend\.runtime\.launch\(world\.id\)/);
  assert.match(wizard, /runtimeEulaAccept/);
});

test('Mods panel supplies only canonical local artifacts and exposes exact backend verification', async () => {
  const html = await text('index.html');
  const app = await text('app.js');
  const adapter = await text('backend-adapter.js');
  const tauriMain = await desktopText('src-tauri/src/main.rs');
  assert.match(html, /id="modsPanel"/);
  assert.match(html, /Supply required JAR/);
  assert.match(html, /does not change the world's signed modpack/);
  assert.match(app, /backend\.mods\.status/);
  assert.match(app, /Remove local copy/);
  assert.match(adapter, /world_mods_status/);
  assert.match(adapter, /world_mods_add/);
  assert.match(adapter, /world_mods_remove/);
  assert.match(adapter, /open_world_mods_folder/);
  assert.match(tauriMain, /"mods-status"\.into\(\)/);
  assert.match(tauriMain, /"mods-add"\.into\(\)/);
  assert.match(tauriMain, /"mods-remove"\.into\(\)/);
});

test('Desktop Stop world waits for durable sleeping state instead of reporting raw process kill as success', async () => {
  const commands = await desktopText('src-tauri/src/runtime_commands.rs');
  const migration = await desktopText('../../crates/swarm-cli/src/migration.rs');
  assert.match(commands, /"migration-status"\.into\(\)/);
  assert.match(commands, /phase == "sleeping"/);
  assert.doesNotMatch(commands, /processes\.stop_host\(\)/);
  assert.match(migration, /session\.prepare_shutdown/);
  assert.match(migration, /RuntimeDisposition::Sleep/);
  assert.match(migration, /save_sleep_record/);
});
