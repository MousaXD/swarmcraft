# SwarmCraft Fabric integration

Stage 7 target. The Fabric mod stays thin and owns Minecraft lifecycle integration only: save barriers,
world path/version/fingerprint reporting, readiness, launch/stop coordination, and player connection
information. Distributed-systems logic remains in Rust.

The isolated #65 ownerless permission guard and explicit test-only probe are
described in [the permission RFC](../../docs/rfcs/ownerless-permissions.md).
They do not authorize live ownerless admission or V1 authority.

The optional [Fabric client reconnect component](../../docs/CLIENT_RECONNECT.md)
has a separate client-only JAR and explicit `clientReconnectJar` /
`clientReconnectCheck` tasks. It is not included in the server bridge,
managed runtime installation or release artifacts.

The managed server permit watcher requires the exact epoch/fencing
generation supplied by the matched Rust supervisor. A changing string,
wrong generation, malformed counter, missing file or rolled-back heartbeat
is not fresh authority. An observation deadline cannot be renewed after
expiry; no live route is attested by an unbound legacy launcher. Upgrade
the supervisor and bridge together after safely stopping the old runtime.
The isolated reference runtime deliberately provides no authority binding
and no permit, and remains unable to attest readiness.

Run the pure observer regression with the normal Java 25/Gradle toolchain:

```sh
gradle --offline authorityPermitCheck
```

This checks the local observer, not distributed quorum or old-JVM exit.
The normal `gradle build` also runs both standalone server regression
mains (`authorityPermitCheck` and `runtimeChallengeCheck`); they are not
discovered as JUnit tests.
