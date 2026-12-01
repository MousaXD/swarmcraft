package dev.swarmcraft.fabric;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.nio.file.Path;
import java.time.Duration;

/**
 * Denial-only observation of the Rust publisher's exact generation and
 * monotonically increasing unsigned heartbeat. This is not a quorum proof.
 * Once the observation deadline expires, a late file update cannot revive it.
 */
final class AuthorityPermitWatch {
    static final String GENERATION_ENV = "SWARMCRAFT_AUTHORITY_PERMIT_GENERATION";
    private static final int MAX_BYTES = 128;
    private static final long START_NANOS = Duration.ofSeconds(15).toNanos();
    private static final long LIVE_NANOS = Duration.ofSeconds(6).toNanos();

    private record Generation(long epoch, long fence) {}
    private record Permit(Generation generation, long heartbeat) {}

    private final Generation expected;
    private final long started;
    private Long highest;
    private Long lastAdvance;
    private boolean baseline;
    private boolean live;
    private boolean expired;

    AuthorityPermitWatch(String binding, long started) {
        expected = parseGeneration(binding);
        this.started = started;
    }

    private static long unsigned(String value) {
        if (!value.matches("[0-9]{1,20}")) throw new NumberFormatException("invalid unsigned counter");
        return Long.parseUnsignedLong(value);
    }

    private static Generation parseGeneration(String binding) {
        if (binding == null || binding.length() > MAX_BYTES) return null;
        String[] parts = binding.split(" ", -1);
        if (parts.length != 2) return null;
        try {
            return new Generation(unsigned(parts[0]), unsigned(parts[1]));
        } catch (NumberFormatException error) {
            return null;
        }
    }

    private static Permit parse(String value) {
        if (value == null || value.length() > MAX_BYTES) return null;
        String[] parts = value.trim().split("\\s+");
        if (parts.length != 3) return null;
        try {
            return new Permit(new Generation(unsigned(parts[0]), unsigned(parts[1])), unsigned(parts[2]));
        } catch (NumberFormatException error) {
            return null;
        }
    }

    static String read(Path path) throws IOException {
        if (!Files.isRegularFile(path, LinkOption.NOFOLLOW_LINKS)) {
            throw new IOException("authority permit is not a regular file");
        }
        try (var stream = Files.newInputStream(path, LinkOption.NOFOLLOW_LINKS)) {
            byte[] bytes = stream.readNBytes(MAX_BYTES + 1);
            if (bytes.length == 0 || bytes.length > MAX_BYTES) {
                throw new IOException("authority permit is empty or exceeds its bounded size");
            }
            return new String(bytes, StandardCharsets.US_ASCII);
        }
    }

    synchronized void observe(String text, long now) {
        if (expired(now)) return;
        Permit permit = parse(text);
        if (expected == null || permit == null || !expected.equals(permit.generation)) {
            invalidate();
            return;
        }
        if (highest != null && Long.compareUnsigned(permit.heartbeat, highest) < 0) {
            invalidate();
            return;
        }
        if (highest != null && permit.heartbeat == highest) return;
        highest = permit.heartbeat;
        if (!baseline) {
            baseline = true;
            return;
        }
        lastAdvance = now;
        live = true;
    }

    private void invalidate() {
        // Retain the high-water counter and existing shutdown deadline.
        // A malformed or missing file cannot restart the observation window.
        baseline = false;
        live = false;
    }

    synchronized boolean expired(long now) {
        long origin = lastAdvance == null ? started : lastAdvance;
        long limit = lastAdvance == null ? START_NANOS : LIVE_NANOS;
        if (now - origin >= limit) {
            expired = true;
            live = false;
        }
        return expired;
    }

    synchronized boolean live(long now) {
        return !expired(now) && live;
    }
}
