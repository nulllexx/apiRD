# Native Minecraft control on Apple silicon

The Rust mc-control process owns one Java 21 child. It handles the same queue, results, status, stdout and stats that the API already uses. No container runtime or Docker socket is required on the Mac. Linux uses the Docker Compose controller. Never run both workers against the same directory.

## Before enabling the service

1. Use a disposable world for rehearsal. Stop the old server before copying production data. Restore the entire server tree under /Users/Shared/Server/minecraft including software.jar, server.properties, eula.txt, .env, plugins, worlds and mods. Check native mod dependencies for ARM64 macOS.
2. Use a non-admin service account named minecraft or edit UserName in the plist. Set up /Users/Shared/Server/{minecraft,control,secrets} under a restricted parent. The service needs write access to minecraft and control. Keep control outside the web file browser's server root. Start with an empty control directory. Give the API account access to the queue and game files it manages with inherited ACLs if it runs separately.
3. Put only the RCON password in /Users/Shared/Server/secrets/rcon-password, readable by the service account (mode 0600). Match server.properties, enable RCON on 29875 and set the API's RCON_PASSWORD separately. The former loopback-only Docker mapping is gone. Block incoming TCP 29875 on every external interface including LAN and IPv6 before starting Java. Verify a second machine cannot reach it and local RCON works. The client address below does not restrict Java's listener.
4. Disable the old ServerUtils deployment restart step for this target. It still calls Docker Compose. Use the existing authenticated panel restart after deploying plugins. The API and other services have their own deployment steps.

## Build and install

Run from the apiRD root with Rust and Xcode command line tools installed. Review paths and account in the plist first.

```sh
brew install openjdk@21
cargo build --manifest-path src/Cargo.toml --release --locked --bin mc-control
sudo install -d -o root -g wheel -m 755 /usr/local/libexec
sudo install -o root -g wheel -m 755 src/target/release/mc-control /usr/local/libexec/mc-control
plist=ro.raindrippy.mc-control.plist
plutil -lint "deploy/macos/$plist"
sudo install -o root -g wheel -m 644 "deploy/macos/$plist" "/Library/LaunchDaemons/$plist"
sudo launchctl bootstrap system "/Library/LaunchDaemons/$plist"
sudo launchctl print system/ro.raindrippy.mc-control
```

Set these in the native API environment, remove any old /mcserver overrides and restart the API. Configure archive, backup, staging and other API data paths separately.

```dotenv
CONTROL_DIR=/Users/Shared/Server/control
MINECRAFT_SERVER_DIR=/Users/Shared/Server/minecraft
RCON_ADDRESS=127.0.0.1:29875
```

## Operating checks

- The controller starts at boot. Minecraft stays stopped until Start or Restart. An intentional stop or Java crash leaves the world offline for inspection. Never launch the JAR independently. The Java arguments in src/src/bin/jvm.args are compiled into the binary, including the original 4 GiB heap and G1 options.
- Start from the panel. Running means the process is alive. Confirm full startup in logs/latest.log, join, make a test change, restart and verify persistence. Check logs/console.log for startup errors. CPU and memory show process CPU and resident bytes relative to host RAM. Rotate the append-only console log while stopped.
- The API retains its save-all flush step. The controller sends stop over RCON with stdin fallback and waits up to 180 seconds for exit. On failure it reports an error and does not start a replacement. Check control/controller.log and Java logs before retrying. Queue commands older than 60 seconds expire. Stats and status older than 30 seconds are treated as unavailable during long operations.
- Before maintenance, stop Minecraft from the panel and verify control/status says stopped. Then run `sudo launchctl bootout system/ro.raindrippy.mc-control`. A stale control/java.active marker blocks startup after an unclean exit. Check processes, ports and world integrity before manually clearing it. Never clear this file while a JVM may still be using the world.
- Test the worker locally with `cargo test --manifest-path src/Cargo.toml --locked --bin mc-control`. Tests use disposable stand-ins for Java and require no live server.

## API listener for a private Mac preview

Set BIND_ADDRESS=127.0.0.1 and PORT=15000 in the API's environment. With no override the Linux-compatible default is 0.0.0.0:5000. BIND_ADDRESS takes a literal IPv4 or IPv6 address. Invalid or empty overrides prevent startup.

Point the preview nginx API and protected page routes at http://127.0.0.1:15000 and leave the public Linux nginx configuration unchanged. Keep CONTROL_DIR, MINECRAFT_SERVER_DIR, RCON_ADDRESS and RCON_PASSWORD consistent with the preview controller. Set PUBLIC_SITE_URL and CORS_ORIGIN to the browser's local origin. Rewrite the production login redirects on the preview proxy. Verify /api/status/status through both listeners and check that /api/admin/console/power/status rejects anonymous requests.
