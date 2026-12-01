package dev.swarmcraft.fabric;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/** Real child JVMs: neither a shutdown hook nor a stalled server queue
 * may prevent terminal nonzero exit. Never run the halt in the test parent. */
public final class TerminalRuntimeFenceTest {
    public static void main(String[] args) throws Exception {
        if (args.length == 2) {
            runChild(args[0], Path.of(args[1]));
            return;
        }
        for (String mode : new String[] {"saved", "hung-queue", "hung-save"}) {
            Path marker = Files.createTempFile("swarmcraft-terminal-fence-", ".txt");
            try {
                Process child = new ProcessBuilder(Path.of(System.getProperty("java.home"), "bin", "java").toString(),
                    "-cp", System.getProperty("java.class.path"), TerminalRuntimeFenceTest.class.getName(),
                    mode, marker.toString()).inheritIO().start();
                try {
                    if (!child.waitFor(TerminalRuntimeFence.SAVE_GRACE.toSeconds() + 5, TimeUnit.SECONDS)) {
                        throw new AssertionError(mode + ": terminal child did not exit");
                    }
                    if (child.exitValue() != 75) throw new AssertionError(mode + ": wrong exit " + child.exitValue());
                    String expected = switch (mode) {
                        case "saved" -> "saved";
                        case "hung-save" -> "save-entered";
                        default -> "queue-entered";
                    };
                    if (!Files.readString(marker).equals(expected)) throw new AssertionError(mode + ": missing save/queue evidence");
                } finally {
                    if (child.isAlive()) {
                        child.destroyForcibly();
                        child.waitFor();
                    }
                }
            } finally {
                Files.deleteIfExists(marker);
            }
            System.out.println("TERMINAL_RUNTIME_FENCE_PASS " + mode);
        }
    }

    private static void runChild(String mode, Path marker) throws Exception {
        // This hook would block System.exit indefinitely. halt must bypass it.
        Runtime.getRuntime().addShutdownHook(new Thread(TerminalRuntimeFenceTest::block));
        TerminalRuntimeFence fence = new TerminalRuntimeFence();
        fence.begin(task -> {
            if (mode.equals("hung-queue")) {
                write(marker, "queue-entered");
                block();
            } else {
                task.run();
            }
        }, () -> {
            if (mode.equals("hung-save")) {
                write(marker, "save-entered");
                block();
            }
            write(marker, "saved");
        }, 75);
        throw new AssertionError("terminal fence returned without termination");
    }

    private static void write(Path marker, String value) {
        try { Files.writeString(marker, value); }
        catch (Exception failure) { throw new AssertionError(failure); }
    }

    private static void block() {
        try { new CountDownLatch(1).await(); }
        catch (InterruptedException failure) { throw new AssertionError(failure); }
    }
}
