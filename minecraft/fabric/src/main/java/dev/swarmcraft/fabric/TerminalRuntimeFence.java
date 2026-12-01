package dev.swarmcraft.fabric;

import java.time.Duration;
import java.util.concurrent.Executor;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.locks.LockSupport;

/**
 * One irreversible, noncanonical termination per managed JVM. Minecraft's
 * shutdown hooks can join the server thread; System.exit on that thread can
 * therefore deadlock forever. Give a local save a bounded opportunity, but
 * never let the server queue, save, IPC, or shutdown hooks own the deadline.
 */
final class TerminalRuntimeFence {
    static final Duration SAVE_GRACE = Duration.ofSeconds(10);
    private final AtomicBoolean started = new AtomicBoolean();

    boolean active() {
        return started.get();
    }

    void begin(Executor server, Runnable save, int exitCode) {
        begin(server, save, exitCode, () -> {});
    }

    void begin(Executor server, Runnable save, int exitCode, Runnable armed) {
        if (exitCode == 0) throw new IllegalArgumentException("terminal fence requires nonzero exit");
        if (!started.compareAndSet(false, true)) return;
        final long deadline = System.nanoTime() + SAVE_GRACE.toNanos();
        Thread deadlineThread = new Thread(() -> {
            long remaining;
            while ((remaining = deadline - System.nanoTime()) > 0) {
                LockSupport.parkNanos(remaining);
                // Interrupts must not cancel terminal fencing or spin.
                Thread.interrupted();
            }
            Runtime.getRuntime().halt(exitCode);
        }, "swarmcraft-terminal-exit-deadline");
        deadlineThread.setDaemon(false);
        deadlineThread.start();
        armed.run();
        // Arm the independent deadline BEFORE submitting the save.
        server.execute(() -> {
            try {
                save.run();
            } finally {
                // The best-effort local save is NOT a signed checkpoint.
                // Halt bypasses hooks that wait on this very server thread.
                Runtime.getRuntime().halt(exitCode);
            }
        });
    }
}
