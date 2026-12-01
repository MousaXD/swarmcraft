package dev.swarmcraft.fabric;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;

/** Deterministic local observer tests, not a JVM termination or quorum proof. */
public final class AuthorityPermitWatchTest {
    private static final long S = 1_000_000_000L;
    private static int checks;

    private static void check(boolean condition, String reason) {
        checks++;
        if (!condition) throw new AssertionError(reason);
    }

    private static AuthorityPermitWatch live() {
        var watch = new AuthorityPermitWatch("4 9", 0);
        watch.observe("4 9 100\n", S);
        check(!watch.live(S), "first sample is a baseline");
        watch.observe("4 9 101\n", 2*S);
        check(watch.live(2*S), "strictly increasing exact generation");
        return watch;
    }

    public static void main(String[] args) throws IOException {
        var frozen = live();
        frozen.observe("4 9 101\n", 7*S);
        check(frozen.live(7*S), "unchanged sample does not renew");
        frozen.observe("4 9 102\n", 8*S);
        check(frozen.expired(8*S) && !frozen.live(8*S), "late update cannot resurrect expired permit");

        var startup = new AuthorityPermitWatch("4 9", 0);
        startup.observe("4 9 1", 14*S);
        startup.observe("4 9 2", 15*S);
        check(startup.expired(15*S) && !startup.live(15*S), "startup deadline precedes late renewal");

        for (String bad : new String[] {null, "", "garbage", "4 9 102 extra", "4 9 -1",
                "4 9 +102", "4 9 18446744073709551616", "5 10 102", "4 10 102", "4 9 99",
                "4 9 102" + " ".repeat(129)}) {
            var watch = live();
            watch.observe(bad, 3*S);
            check(!watch.live(3*S), "invalid sample denies readiness: " + bad);
            watch.observe("4 9 100", 4*S);
            watch.observe("4 9 101", 4*S);
            check(!watch.live(4*S), "rollback cannot reset high water");
            watch.observe("4 9 102", 5*S);
            check(!watch.live(5*S), "recovery needs a new baseline");
            watch.observe("4 9 103", 6*S);
            check(watch.live(6*S), "two genuinely new observations recover before expiry");
        }

        for (String binding : new String[] {null, "", "4", "4 -9", "4 9 extra", "5 10"}) {
            var watch = new AuthorityPermitWatch(binding, 0);
            watch.observe("4 9 1", S);
            watch.observe("4 9 2", 2*S);
            check(!watch.live(2*S), "absent or different launch generation fails closed");
        }
        var unsigned = new AuthorityPermitWatch("18446744073709551615 9", 0);
        unsigned.observe("18446744073709551615 9 9223372036854775807", S);
        unsigned.observe("18446744073709551615 9 9223372036854775808", 2*S);
        check(unsigned.live(2*S), "unsigned Rust u64 counters cross Java signed boundary");

        Path temp = Files.createTempDirectory("authority-permit-watch-");
        Path permit = temp.resolve("permit");
        try {
            Files.writeString(permit, "4 9 103\n");
            check(AuthorityPermitWatch.read(permit).equals("4 9 103\n"), "bounded regular file");
            Files.writeString(permit, "x".repeat(129));
            try {
                AuthorityPermitWatch.read(permit);
                throw new AssertionError("oversized file accepted");
            } catch (IOException expected) {
                checks++;
            }
            Files.delete(permit);
            try {
                AuthorityPermitWatch.read(permit);
                throw new AssertionError("absent file accepted");
            } catch (IOException expected) {
                checks++;
            }
        } finally {
            Files.deleteIfExists(permit);
            Files.deleteIfExists(temp);
        }
        System.out.println("AuthorityPermitWatch: " + checks + " checks passed");
    }
}
