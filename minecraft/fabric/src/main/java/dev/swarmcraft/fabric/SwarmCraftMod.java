package dev.swarmcraft.fabric;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.SecureRandom;
import java.time.Duration;
import java.util.HexFormat;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

import net.fabricmc.api.ModInitializer;
import net.fabricmc.fabric.api.event.lifecycle.v1.ServerLifecycleEvents;
import net.fabricmc.loader.api.FabricLoader;
import net.minecraft.server.MinecraftServer;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

public final class SwarmCraftMod implements ModInitializer {
    public static final String MOD_ID = "swarmcraft";
    private static final Logger LOGGER = LoggerFactory.getLogger(MOD_ID);
    private static final Duration CONNECT_TIMEOUT = Duration.ofSeconds(10);
    private static final Duration CONTROLLER_TIMEOUT = Duration.ofSeconds(8);
    private static final Duration CONTROLLER_POLL_INTERVAL = Duration.ofMillis(250);
    private static final Duration PERMIT_POLL_INTERVAL = Duration.ofMillis(250);
    private static final TerminalRuntimeFence TERMINAL_FENCE = new TerminalRuntimeFence();
    private static volatile Bridge bridge;
    private static volatile PermitGuard permitGuard;

    @Override
    public void onInitialize() {
        // Validate the isolated policy pin before any managed server starts.
        OwnerlessPermissionGuard.active();
        ServerLifecycleEvents.SERVER_STARTED.register(SwarmCraftMod::serverStarted);
        ServerLifecycleEvents.SERVER_STOPPING.register(server -> closeRuntimeGuards());
    }

    private static void serverStarted(MinecraftServer server) {
        if (OwnerlessPermissionGuard.active()) {
            if (!server.getPlayerList().getOps().isEmpty()) {
                // Imported operator lists are not accepted in this mode.
                throw new IllegalStateException("Ownerless permission lab requires an empty operator list");
            }
            LOGGER.info("SwarmCraft ownerless permission lab active: {}; no live admission", OwnerlessPermissionGuard.binding());
            return;
        }
        String host = System.getenv("SWARMCRAFT_IPC_HOST");
        String port = System.getenv("SWARMCRAFT_IPC_PORT");
        String token = System.getenv("SWARMCRAFT_IPC_TOKEN");
        if (host == null || port == null || token == null) {
            LOGGER.info("SwarmCraft IPC environment is not present; running as a normal Fabric server");
            return;
        }

        try {
            InetAddress address = InetAddress.getByName(host);
            if (!address.isLoopbackAddress()) {
                throw new IllegalArgumentException("SWARMCRAFT_IPC_HOST must resolve to loopback");
            }
            Bridge next = new Bridge(server, address, Integer.parseInt(port), token);
            next.start();
            bridge = next;

            String worldDirectory = valueOrEmpty(System.getenv("SWARMCRAFT_WORLD_DIR"));
            PermitGuard guard = PermitGuard.createIfRequired(server, worldDirectory);
            if (guard != null) {
                guard.start();
                permitGuard = guard;
            }
        } catch (Exception error) {
            LOGGER.error("Unable to start authenticated SwarmCraft lifecycle bridge; managed runtime will fail closed", error);
            failClosedRuntime(server, "authenticated lifecycle bridge startup failed", 76);
        }
    }

    private static void closeRuntimeGuards() {
        Bridge current = bridge;
        bridge = null;
        if (current != null) {
            current.close();
        }
        PermitGuard guard = permitGuard;
        permitGuard = null;
        if (guard != null) {
            guard.close();
        }
    }

    private static final class PermitGuard implements AutoCloseable {
        private final MinecraftServer server;
        private final Path permitPath;
        private final AtomicBoolean closed = new AtomicBoolean();
        private final AuthorityPermitWatch watch;

        private PermitGuard(MinecraftServer server, Path permitPath) {
            this.server = server;
            this.permitPath = permitPath;
            this.watch = new AuthorityPermitWatch(System.getenv(AuthorityPermitWatch.GENERATION_ENV), System.nanoTime());
        }

        private static PermitGuard createIfRequired(MinecraftServer server, String worldDirectory) throws IOException {
            if (worldDirectory.isBlank()) {
                throw new IOException("managed SwarmCraft runtime has no world directory");
            }
            Path world = Path.of(worldDirectory).toAbsolutePath().normalize();
            Path worldIdDirectory = world.getParent();
            Path runtimeDirectory = worldIdDirectory == null ? null : worldIdDirectory.getParent();
            Path dataRoot = runtimeDirectory == null ? null : runtimeDirectory.getParent();
            if (worldIdDirectory == null || dataRoot == null || worldIdDirectory.getFileName() == null) {
                throw new IOException("cannot derive SwarmCraft data root from world directory");
            }
            String worldHex = worldIdDirectory.getFileName().toString();
            Path descriptor = dataRoot.resolve("worlds").resolve(worldHex).resolve("metadata").resolve("descriptor.json");
            // The owning Rust supervisor supplies the policy from the
            // accepted signed epoch. A daemon-managed quorum-of-one MUST
            // have a live permit too; otherwise its first route can never
            // be proven and a subsequent membership expansion is unguarded.
            String policy = System.getenv("SWARMCRAFT_REQUIRE_AUTHORITY_PERMIT");
            if (policy != null && !policy.equals("true") && !policy.equals("false")) {
                throw new IOException("invalid SwarmCraft authority permit policy");
            }
            // Older launchers retain the previous conservative multi-member
            // protection. An explicit false cannot exempt a shared world.
            if (!"true".equals(policy) && countMembers(descriptor) <= 1) {
                return null;
            }
            Path permit = dataRoot.resolve("control").resolve(worldHex).resolve("authority.permit");
            LOGGER.info("SwarmCraft authority permit guard enabled for managed world {}", worldHex);
            return new PermitGuard(server, permit);
        }

        private static int countMembers(Path descriptor) throws IOException {
            String json = Files.readString(descriptor, StandardCharsets.UTF_8);
            int count = 0;
            int offset = 0;
            String needle = "\"peer_id\"";
            while ((offset = json.indexOf(needle, offset)) >= 0) {
                count++;
                offset += needle.length();
            }
            return count;
        }

        private void start() {
            Thread watcher = new Thread(this::watchLoop, "swarmcraft-authority-permit");
            watcher.setDaemon(true);
            watcher.start();
        }

        private void watchLoop() {
            // Distinguish a once-current heartbeat that became stale from a
            // deliberately lower heartbeat. Keep a small bounded set of
            // distinct numeric samples per rejection kind, not every poll.
            var reported = new java.util.EnumMap<AuthorityPermitWatch.Observation, java.util.Set<String>>(AuthorityPermitWatch.Observation.class);
            while (!closed.get()) {
                if (watch.expired(System.nanoTime())) {
                    expire("authority permit observation deadline expired");
                    return;
                }
                String observed = null;
                try {
                    observed = AuthorityPermitWatch.read(permitPath);
                } catch (IOException | SecurityException | UnsupportedOperationException ignored) {
                    // Missing, malformed or unreadable evidence denies readiness.
                }
                var result = watch.observe(observed, System.nanoTime());
                switch (result) {
                    case WRONG_EPOCH, WRONG_FENCE, REGRESSING -> {
                        var samples = reported.computeIfAbsent(result, ignored -> new java.util.HashSet<>());
                        String sample = observed.trim().replaceAll("\\s+", " ");
                        if (samples.size() < 8 && samples.add(sample)) {
                            LOGGER.warn("SwarmCraft rejected authority permit: {} sample={}", result, sample);
                        }
                    }
                    default -> {}
                }
                if (watch.expired(System.nanoTime())) {
                    expire("authority permit observation deadline expired");
                    return;
                }
                try {
                    Thread.sleep(PERMIT_POLL_INTERVAL.toMillis());
                } catch (InterruptedException error) {
                    Thread.currentThread().interrupt();
                    expire("authority permit watcher interrupted");
                    return;
                }
            }
        }

        // A route readiness challenge requires a current, changing permit,
        // not merely a file that happens to exist. Until the guard has seen
        // two successive controller heartbeats (or after it expires), refuse.
        private boolean hasLivePermit() {
            return !TERMINAL_FENCE.active() && !closed.get() && watch.live(System.nanoTime());
        }

        private void expire(String reason) {
            if (!closed.compareAndSet(false, true)) {
                return;
            }
            LOGGER.error("SwarmCraft authority permit lost: {}. Saving then terminating non-canonically.", reason);
            failClosedRuntime(server, reason, 75);
        }

        @Override
        public void close() {
            closed.set(true);
        }
    }

    private static final class Bridge implements AutoCloseable {
        private final MinecraftServer server;
        private final InetAddress host;
        private final int port;
        private final String token;
        // Generated by the running Java process, never read from a persisted Ready report.
        private final String runtimeInstanceNonce;
        private final AtomicBoolean closed = new AtomicBoolean();
        private final AtomicBoolean controllerFailureStarted = new AtomicBoolean();
        private final RuntimeChallengeSlot runtimeChallenges = new RuntimeChallengeSlot();
        // Do not run refusal I/O on the lease watchdog: its heartbeat
        // expiry check must remain independent even if the socket stalls.
        private final ScheduledThreadPoolExecutor challengeTimer = new ScheduledThreadPoolExecutor(1, task -> {
            Thread thread = new Thread(task, "swarmcraft-runtime-challenge-deadline");
            thread.setDaemon(true);
            return thread;
        });
        private volatile long lastControllerHeartbeatNanos;
        private Socket socket;
        private BufferedWriter writer;

        private Bridge(MinecraftServer server, InetAddress host, int port, String token) {
            this.server = server;
            this.host = host;
            this.port = port;
            this.token = token;
            byte[] random = new byte[32];
            new SecureRandom().nextBytes(random);
            this.runtimeInstanceNonce = HexFormat.of().formatHex(random);
            challengeTimer.setRemoveOnCancelPolicy(true);
        }

        private void start() throws IOException {
            socket = new Socket();
            socket.connect(new InetSocketAddress(host, port), Math.toIntExact(CONNECT_TIMEOUT.toMillis()));
            socket.setTcpNoDelay(true);
            writer = new BufferedWriter(new OutputStreamWriter(socket.getOutputStream(), StandardCharsets.UTF_8));
            send("AUTH\t" + token);
            sendWorldInfo();
            lastControllerHeartbeatNanos = System.nanoTime();

            Thread reader = new Thread(this::readerLoop, "swarmcraft-ipc-reader");
            reader.setDaemon(true);
            reader.start();
            Thread watchdog = new Thread(this::controllerWatchLoop, "swarmcraft-controller-lease");
            watchdog.setDaemon(true);
            watchdog.start();
            LOGGER.info("SwarmCraft lifecycle bridge connected to local controller");
        }

        private void sendWorldInfo() throws IOException {
            String minecraft = FabricLoader.getInstance()
                .getModContainer("minecraft")
                .map(container -> container.getMetadata().getVersion().getFriendlyString())
                .orElse("unknown");
            String loader = FabricLoader.getInstance()
                .getModContainer("fabricloader")
                .map(container -> container.getMetadata().getVersion().getFriendlyString())
                .orElse("unknown");
            String worldDirectory = valueOrEmpty(System.getenv("SWARMCRAFT_WORLD_DIR"));
            String compatibility = valueOrEmpty(System.getenv("SWARMCRAFT_COMPAT_FINGERPRINT"));
            int javaMajor = Runtime.version().feature();
            send("WORLD_INFO\t" + encode(minecraft) + "\t" + encode(loader) + "\t" + encode(worldDirectory) + "\t" + compatibility + "\t" + javaMajor);
        }

        private void readerLoop() {
            try (BufferedReader reader = new BufferedReader(new InputStreamReader(socket.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while (!closed.get() && (line = reader.readLine()) != null) {
                    handle(line);
                }
                if (!closed.get()) {
                    controllerLost("authenticated controller closed the IPC connection", null);
                }
            } catch (IOException error) {
                if (!closed.get()) {
                    controllerLost("authenticated controller IPC failed", error);
                }
            }
        }

        private void controllerWatchLoop() {
            while (!closed.get() && !controllerFailureStarted.get()) {
                long now = System.nanoTime();
                if (elapsed(lastControllerHeartbeatNanos, now).compareTo(CONTROLLER_TIMEOUT) >= 0) {
                    controllerLost("authenticated controller heartbeat expired", null);
                    return;
                }
                try {
                    Thread.sleep(CONTROLLER_POLL_INTERVAL.toMillis());
                } catch (InterruptedException error) {
                    Thread.currentThread().interrupt();
                    return;
                }
            }
        }

        private void controllerLost(String reason, Exception cause) {
            if (closed.get() || !controllerFailureStarted.compareAndSet(false, true)) {
                return;
            }
            if (cause == null) {
                LOGGER.error("SwarmCraft controller ownership lost: {}. Saving and stopping server.", reason);
            } else {
                LOGGER.error("SwarmCraft controller ownership lost: {}. Saving and stopping server.", reason, cause);
            }
            failClosedRuntime(server, reason, 76);
        }

        private void handle(String line) {
            String[] fields = line.split("\\t", -1);
            if (fields.length == 3 && fields[0].equals("RUNTIME_CHALLENGE")) {
                // Only a live authenticated controller can use this IPC connection.
                // A challenge is answered on the server thread after SERVER_STARTED,
                // not from an old migration report or the launch configuration.
                if (!fields[1].matches("[0-9]{1,20}") || !fields[2].matches("[0-9a-f]{64}")) {
                    LOGGER.warn("Ignoring malformed SwarmCraft runtime challenge");
                    return;
                }
                lastControllerHeartbeatNanos = System.nanoTime();
                String requestId = fields[1];
                String nonce = fields[2];
                queueRuntimeChallenge(requestId, nonce);
                return;
            }
            if (fields.length != 2) {
                LOGGER.warn("Ignoring malformed SwarmCraft IPC command");
                return;
            }
            lastControllerHeartbeatNanos = System.nanoTime();
            if (fields[0].equals("CONTROLLER_HEARTBEAT")) {
                return;
            }
            String requestId = fields[1];
            switch (fields[0]) {
                case "SAVE_BARRIER" -> server.execute(() -> runSaveBarrier(requestId, false));
                case "PREPARE_SHUTDOWN" -> server.execute(() -> runSaveBarrier(requestId, true));
                default -> LOGGER.warn("Ignoring unknown SwarmCraft IPC command: {}", fields[0]);
            }
        }

        private void queueRuntimeChallenge(String requestId, String nonce) {
            RuntimeChallengeSlot.Pending pending = runtimeChallenges.begin(requestId, System.nanoTime());
            if (pending == null) {
                sendRuntimeResponse(RuntimeChallengeSlot.refusal(requestId));
                return;
            }
            try {
                var deadline = challengeTimer.schedule(
                    () -> pending.refuse(this::sendRuntimeResponse),
                    RuntimeChallengeSlot.BUDGET_NANOS, TimeUnit.NANOSECONDS);
                try {
                    server.execute(() -> {
                        try {
                            if (!pending.completed()) {
                                String reply = runtimeChallengeReply(requestId, nonce);
                                pending.finish(reply, System.nanoTime(), this::sendRuntimeResponse);
                            }
                        } finally {
                            deadline.cancel(false);
                            runtimeChallenges.release(pending);
                        }
                    });
                } catch (RuntimeException error) {
                    deadline.cancel(false);
                    pending.refuse(this::sendRuntimeResponse);
                    runtimeChallenges.release(pending);
                }
            } catch (RuntimeException error) {
                pending.refuse(this::sendRuntimeResponse);
                runtimeChallenges.release(pending);
            }
        }

        private void sendRuntimeResponse(String response) {
            try {
                send(response);
            } catch (IOException error) {
                controllerLost("failed to report runtime-readiness result", error);
            }
        }

        private String runtimeChallengeReply(String requestId, String challengeNonce) {
            try {
                PermitGuard guard = permitGuard;
                if (TERMINAL_FENCE.active() || closed.get() || controllerFailureStarted.get() || guard == null || !guard.hasLivePermit()) {
                    throw new IOException("managed server authority guard is not live");
                }
                String worldDirectory = valueOrEmpty(System.getenv("SWARMCRAFT_WORLD_DIR"));
                String compatibility = valueOrEmpty(System.getenv("SWARMCRAFT_COMPAT_FINGERPRINT"));
                // Mojang's officially mapped 26.1.2 MinecraftServer API uses
                // getPort() (the old Yarn name was getServerPort()). Read
                // the live server object, not a saved server.properties port.
                int serverPort = server.getPort();
                if (worldDirectory.isBlank() || !compatibility.matches("[0-9a-f]{64}")
                    || serverPort <= 0 || serverPort > 65535) {
                    throw new IOException("managed Fabric runtime identity or listener is unavailable");
                }
                return "RUNTIME_READY\t" + requestId + "\t" + challengeNonce + "\t"
                    + runtimeInstanceNonce + "\t" + serverPort + "\t"
                    + encode(Path.of(worldDirectory).toAbsolutePath().normalize().toString()) + "\t" + compatibility;
            } catch (Exception error) {
                LOGGER.warn("Refusing SwarmCraft runtime-readiness challenge", error);
                return RuntimeChallengeSlot.refusal(requestId);
            }
        }

        private void runSaveBarrier(String requestId, boolean shutdown) {
            try {
                if (TERMINAL_FENCE.active()) throw new IOException("managed runtime is terminally fenced");
                saveEverything(server);
                if (TERMINAL_FENCE.active()) throw new IOException("managed runtime is terminally fenced");
                send((shutdown ? "READY_FOR_SHUTDOWN" : "SAVE_COMPLETE") + "\t" + requestId);
                if (shutdown) {
                    requestServerStop(server);
                }
            } catch (Exception error) {
                LOGGER.error("SwarmCraft save barrier failed", error);
                try {
                    send("ERROR\t" + requestId + "\tSAVE_FAILED");
                } catch (IOException ignored) {
                    LOGGER.error("Unable to report save-barrier failure to SwarmCraft controller");
                }
            }
        }

        private synchronized void send(String line) throws IOException {
            if (closed.get()) {
                throw new IOException("SwarmCraft bridge is closed");
            }
            writer.write(line);
            writer.newLine();
            writer.flush();
        }

        @Override
        public void close() {
            if (!closed.compareAndSet(false, true)) {
                return;
            }
            challengeTimer.shutdownNow();
            try {
                if (socket != null) {
                    socket.close();
                }
            } catch (IOException error) {
                LOGGER.debug("Error while closing SwarmCraft IPC socket", error);
            }
        }
    }

    private static void failClosedRuntime(MinecraftServer server, String reason, int exitCode) {
        // This is a denial-only action after loss of the authenticated
        // controller or required advancing permit. It never acknowledges a
        // canonical save, and no later IPC/permit update can revive it.
        TERMINAL_FENCE.begin(server::execute, () -> {
            try {
                saveEverything(server);
            } catch (Exception saveError) {
                LOGGER.error("Unable to complete local save while failing closed after {}", reason, saveError);
            }
        }, exitCode, () -> {
            var guard = permitGuard;
            if (guard != null) {
                LOGGER.error("SwarmCraft terminal authority evidence: {}", guard.watch.terminalEvidence(System.nanoTime()));
            }
            LOGGER.error("SwarmCraft terminal shutdown armed: {}; best-effort local save, noncanonical exit within {} seconds",
                reason, TerminalRuntimeFence.SAVE_GRACE.toSeconds());
        });
    }

    private static void saveEverything(MinecraftServer server) throws Exception {
        invokeNoArgIfPresent(server, "savePlayers");
        Method save = findBooleanSaveMethod(server.getClass());
        Object result = save.invoke(server, false, true, true);
        if (result instanceof Boolean success && !success) {
            throw new IOException("Minecraft reported an unsuccessful save");
        }
    }

    private static void requestServerStop(MinecraftServer server) throws Exception {
        for (String name : new String[] {"stopServer", "stop", "halt"}) {
            try {
                Method method = server.getClass().getMethod(name);
                method.setAccessible(true);
                method.invoke(server);
                return;
            } catch (NoSuchMethodException ignored) {
            }
            try {
                Method method = server.getClass().getMethod(name, boolean.class);
                method.setAccessible(true);
                method.invoke(server, false);
                return;
            } catch (NoSuchMethodException ignored) {
            }
        }
        throw new NoSuchMethodException("MinecraftServer has no supported stop method");
    }

    private static Method findBooleanSaveMethod(Class<?> type) throws NoSuchMethodException {
        for (String name : new String[] {"saveEverything", "saveAll", "saveAllChunks", "save"}) {
            try {
                Method method = type.getMethod(name, boolean.class, boolean.class, boolean.class);
                method.setAccessible(true);
                return method;
            } catch (NoSuchMethodException ignored) {
            }
        }
        throw new NoSuchMethodException("MinecraftServer has no supported three-boolean save method");
    }

    private static void invokeNoArgIfPresent(Object target, String name) throws Exception {
        try {
            Method method = target.getClass().getMethod(name);
            method.setAccessible(true);
            method.invoke(target);
        } catch (NoSuchMethodException ignored) {
        }
    }

    private static Duration elapsed(long start, long end) {
        return Duration.ofNanos(Math.max(0L, end - start));
    }

    private static String encode(String value) {
        return HexFormat.of().formatHex(value.getBytes(StandardCharsets.UTF_8));
    }

    private static String valueOrEmpty(String value) {
        return value == null ? "" : value;
    }
}
