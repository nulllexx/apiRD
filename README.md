# apiRD

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)

[![Build and Deploy apiRD](https://github.com/nulllexx/apiRD/actions/workflows/deploy.yml/badge.svg)](https://github.com/nulllexx/apiRD/actions/workflows/deploy.yml)

apiRD is the official repository for the RainDrippy backend API. It manages a load of features, such as accounts, moderation, file uploads and more.

## Stack
- Language: Rust 2021
- Database: MariaDB
- Framework: Actix
- Auth: JWT
- Deployment: Docker & Docker Compose

## Minecraft control

Both deployments use the same API and admin panel. Choose one controller per world by starting the corresponding service.

| Platform | Controller | API configuration |
| --- | --- | --- |
| Linux | The [Compose mc-control service](docker-compose.yml) manages the minecraft container. Only the controller mounts the Docker socket. | Keep the defaults `CONTROL_DIR=/control` and `MINECRAFT_SERVER_DIR=/mcserver`. |
| macOS | The [native mc-control LaunchDaemon](deploy/macos/README.md) runs Java 21 directly. | Set `CONTROL_DIR=/Users/Shared/Server/control` and `MINECRAFT_SERVER_DIR=/Users/Shared/Server/minecraft` for both processes. |

The Linux deployment workflow starts the Compose controller. The macOS setup is separate. During migration, give each controller its own queue and test on a copy of the world. Stop the source before transferring ownership of the live world.

## Access control
Staff access is roles-based (`src/src/access/`). A **role** is a named set of permissions (`console.command`, `users.moderate`, …); an account can hold several roles. Roles are managed in the admin panel's **Roles** tab or under `/api/admin/access/*`.

- The built-in `admin` role holds every permission, including ones added later, and can't be edited or deleted. Only an admin can grant it, and the last one can't be removed.
- Permissions are read from the database on every request, so a grant or revocation takes effect immediately. Session tokens carry no privilege.
- No escalation: you can only create, edit, grant or revoke roles made of permissions you hold yourself. You can't moderate, delete or reset the password of an account that has access you lack.
- Every change is recorded in `access_audit`, shown in the Roles tab.
- On first start-up, accounts with the old `users.is_admin` flag are moved into the `admin` role once, and a starter `moderator` role is created. The `is_admin` column is not read after that.

## Server file browser
The admin panel's **Minecraft Server → Files** view browses `MINECRAFT_SERVER_DIR` (default `/mcserver`). It needs its own `console.files` permission — `console.view` does not include it — and is read-only. Paths can't leave the server directory (symlinks included), credential stores such as `authedPlayers.json` and `.rcon-cli.*` are never served (extend the list with `SERVER_FILES_DENY`), and values of secret-looking config keys like `rcon.password` are masked in both the viewer and downloads. Every file viewed or downloaded is recorded in the console audit log. See `src/src/console/files.rs`.

Text files open in the viewer with syntax highlighting. Two more permissions allow changes; neither is in the starter `moderator` role:

- `console.edit` — edit text config files in place. High trust: configs decide how the server and its mods behave.
- `console.upload` — upload new config files and images. Replacing an existing file also needs `console.edit`.

Whoever holds them, these hold (`src/src/console/files_write.rs`):

- **No code.** Only text config formats (and real images, for uploads) are written. Jars, scripts, `mods/`, `kubejs/` and datapacks are read-only, as are logs and `ops.json` / the whitelist / ban lists (those belong to the Players view).
- **No reaching other permissions.** The `server.properties` keys for RCON, query, online mode, whitelist and op levels are locked, parsed the way Java parses them.
- **Secrets stay put.** Masked values are kept as they are on save. An existing secret can't be changed, removed, moved or copied to another file, and nothing reveals one.
- **Nothing is lost.** Writes are atomic, refused if the file changed since it was opened, and backed up first to `SERVER_FILES_BACKUP_DIR` (outside the server directory; writes are refused if it isn't). If the backup fails, nothing is written.
- **Panel only, and attributed.** Writes need an `X-RD-Panel` header, which pages on other origins can't send, and every attempt, refused ones included, is in the audit log.

## Seasons
The **Minecraft Server → Archives** view ends seasons and keeps a record of each one (`src/src/season/`).

- **End season** (`season.end`) reads the season number, theme, Minecraft version and main world that ServerSideUtils publishes to `plugins/ServerSideUtils/season.json` on start-up, shows what will happen, and asks for the start/end dates, any additional info, and the next season's number, theme and (optional) world seed. Then, with progress shown live:
  1. Players are warned, the world is saved, and the server is stopped through the `mc-control` sidecar. Console power actions are refused until the job finishes.
  2. The main world, its `_nether` and `_the_end`, and `mods/*.jar` are zipped into `Season_<n>.zip`, and the zip's contents are checked against what was written. Other worlds (`eventhub`, `testing`, `authhub`, …) are not archived.
  3. The record is written to `ARCHIVES_DIR/Season_<n>.json` (served at `/archives/`; the folder is created if missing), then the zip is published in `SEASONS_PATH` (served at `/raindrippy/content/`).
  4. `level-seed` is set in `server.properties` (blank for random; nothing else in the file changes) and `SEASON_OVERRIDE_PATH` is written with the next season's number and theme.
  5. The next season's mods and plugins, if any were staged, are installed (see [Next season's mods](#next-seasons-mods)).
  6. Only the archived world folders are deleted; every other world is left untouched.
  7. The server is started and generates the new world, or, if **Start the new season: Later** was chosen, left stopped (see below).

  Nothing is deleted unless every earlier step succeeded. A failure before step 6 undoes what was done (the new record is removed, the settings and mods are put back) and starts the server again. It never replaces an existing zip or record, checks free space first, never follows symlinks and skips anything on the file browser's deny list.
- **At the next restart** (the default). End season checks everything it can, saves the details to `SEASON_PENDING_PATH` and leaves the server running on the old world. The next restart is the end-season job: a scheduled restart, Restart in the Console or the Archives view, or `POST /api/v1/restart`. The server stops, the world is archived and wiped, and it comes back on the new season. A Stop does the same and leaves the server down, so the next Start brings up the new season. Starting a server that is already running doesn't count. The world is archived as soon as the end is queued, without a restart: autosave is paused (`save-off`, `save-all flush` over RCON), the world and mods are zipped, saving is turned back on, and the download and record are published while players keep playing. The restart then zips the final world and replaces that download, keeping any edits made to the record meanwhile. If the server's state is unknown or RCON isn't configured, the early archive is skipped and the restart archives as before. Scheduled restarts wait for an early archive to finish; panel power actions are refused while it runs. Until then the Archives view shows what is queued, with **Archive now** (or **Archive again**, `POST /api/admin/season/pending/archive`), **Restart now** and **Don't end the season** (which also removes an early archive's download and record), and scheduled restart warnings in chat say the season ends. The details are taken off the queue when the job starts, so a failure is reported once in Archives rather than retried at every restart. A queued end that can't be read never blocks a restart: the season just doesn't end with it. A restart that doesn't go through the API (Docker restarting the container, `docker compose restart`) comes back on the old world, and the end stays queued.
- **Records** (`season.archives`) can be created for old seasons and edited (typos, details) from a form. Every record has exactly the same fields, written in the same order with `null` for anything unknown; the server refuses any other shape. Mods are listed by name with their version shortened (`1.21.1-10.7.7.64` becomes `10.7.7`).

### Next season's mods
The End Season dialog, and the Archives view's *Mods & plugins…* dialog, hold the next season's mods and plugins (`src/src/season/next_mods.rs`, `src/src/routes/mods.rs`). Changing them needs `mods.upload`; `season.end` alone can see them. It is the highest-trust permission there is (a jar runs as code on the server with the server's rights), so it is in no starter role.

- **Uploads are staged, never installed straight away.** A jar is received into `MOD_STAGING_DIR` (outside the server directory and every public folder; uploads are refused otherwise), hashed as it arrives, and checked: a mod must carry NeoForge metadata (`META-INF/neoforge.mods.toml` or `mods.toml`; Fabric mods and plugins are refused), a plugin a `plugin.yml` with a name and main class. Names are plain (`[A-Za-z0-9._+-]`, ending `.jar`), and a jar that clashes with another staged one (same file, mod id or plugin name) is refused. At most 128 MiB a jar, 300 jars and 4 GiB in all.
- **Every upload needs the account's password** as well as the permission, is panel-only (`X-RD-Panel`), and is recorded in the console audit log (kind `mods`) with its size and SHA-256, refusals included. So are unstaging, marking a current jar for removal and changing which mods players download.
- **Installed by the season end**, as step 5, while the server is stopped, **or applied mid-season** (below). Each jar's size and hash are checked again first. A staged jar with the same file name, mod id or plugin name as a current one replaces it; current jars can also be marked for removal. Jars that go are moved, not deleted, to `MINECRAFT_SERVER_DIR/.rd-replaced/season-<n>-<id>/`, and if anything fails all of it is undone. The archive zip keeps the old season's mods. Staging is emptied once the season has switched.
- **What is reviewed is what is installed.** The dialog sends a digest of the staged changes with the end-season request, and a request whose digest no longer matches (someone changed the staging meanwhile) is refused with 409. Staging can't be changed while a season end is queued or running; cancel the queued end to change it.
- **The public mods page** (`/mods.html`) lists the mods players need, from `GET /api/season/mods`, with each jar at `/api/season/mods/files/<file>` and all of them in one zip at `/api/season/mods/bundle.zip`. These need no sign-in. A mod's side is read from its `mods.toml` (`displayTest`, `clientSideOnly`, the loader's dependency sides): server-only mods are left out, optional (client-only or either-side-optional) mods too, and a needed mod pulls in the client dependencies it requires. Staff can override the detected side per mod in the dialog (`MOD_SIDES_PATH`); a mod is only served if it is in `MODS_DIR` and needed. The zip is built once per set of mods in `MOD_BUNDLE_DIR`. Mods are redistributed as they are, so check that their licences allow it.
- **Applying mid-season** (`src/src/season/apply.rs`): *Mods & plugins… → Apply now, mid-season* installs what is staged on the current world, with `mods.upload` and the account password, now (`POST /api/admin/mods/apply` with `when: "now"`) or at the next restart (`when: "restart"`, cancelled with `DELETE /api/admin/mods/apply/pending`; a Stop applies it too and leaves the server down). It sends the staged digest like End season, and is refused while a season end is queued or running, or the software is being updated; queueing it freezes staging and blocks queueing a season end until it runs or is cancelled. The job shares the season job slot, so power actions wait for it: players are warned, the world saved and the server stopped; a private snapshot of the world and mods is zipped into `WORLD_SNAPSHOT_DIR` (outside the server and every public folder, mode 0600, newest 3 kept, the oldest removed first if space is short); the staged changes are installed as the season end would (undone if a step fails) and staging emptied; the server is started (only if it was running, for "now") and the job waits up to 15 minutes for RCON to answer, ending with a warning if it doesn't. Removals and downgrades are listed as warnings and need an extra acknowledgement. The last apply this season can be undone (`POST /api/admin/mods/apply/undo`, password): snapshot, then the jars it installed go to `.rd-replaced/<…>/undone/` and the ones it took out come back. Neither rolls the world back; the snapshot is for that, by hand.
- **Client-only mods**: jars players need that the server must not run (a mod's separate client jar, a rendering mod the pack depends on). Added in the same dialog under *Client-only mods for players* (`mods.upload` and the account password, `POST /api/admin/mods/staged/client`, which shares nginx's large-upload location), removed with `DELETE /api/admin/mods/client/<file>`. They are kept in `CLIENT_MODS_DIR`, outside the server directory, the website and `MOD_STAGING_DIR`, and apply straight away: they are listed on `/mods.html` marked *client only*, served and bundled with the server's mods, and a queued season end doesn't freeze them. The season end leaves them alone. A mod the server already runs is refused; set it to Required instead.
- **nginx** must let uploads through: its 1 MB default body limit refuses almost every mod. `nginxRD`'s `bakosmp.d/api.conf` has a location for `/api/admin/mods/staged/` that raises it to 130 MB and streams the body.

### Economy switch
The **Economy** line under the Console's power buttons turns the server economy on or off: `/shop`, selling, `/sendmoney` and the balance on the scoreboard, all together (`src/src/console/economy.rs`). Anyone with `console.view` sees whether it is on and who switched it last; switching it needs `economy.manage` (in no starter role), is panel-only (`X-RD-Panel`), asks for confirmation, and is recorded in the console audit log (kind `economy`).

The API writes `ECONOMY_PATH` (default `/mcserver/plugins/ServerSideUtils/economy.json`) atomically, and ServerSideUtils re-reads it every 2 seconds, so nothing is restarted; with the server stopped it applies at the next start. No file, or one the plugin can't read, means off, and the panel says why. The file is read-only in the Files view, so `console.edit` can't switch the economy around `economy.manage`.

### Server software
The **Software** line under the Console's power buttons shows the Arclight version the server runs, with its NeoForge and Minecraft versions (`console.view`). **Update…** needs `software.update` (in no starter role: the jar runs everything) and installs another Arclight build, or rolls back to one the server ran before (`src/src/console/software.rs`, `src/src/routes/software.rs`).

- **Official builds only.** Builds are listed from Arclight's own file server (`ARCLIGHT_FILES_URL`, the one behind arclight.izzel.io). Only builds for the Minecraft version and loader (`ARCLIGHT_LOADER`, `neoforge`) the server already runs are listed. Stable releases are shown by default, snapshots on request. A different Minecraft version is never offered or installed.
- **Checked by content.** The file server names each build by its SHA-1. A download that doesn't match is thrown away. The jar must say it is Arclight for the right Minecraft version and loader. The copy put in place of `SOFTWARE_JAR_PATH` (`/mcserver/software.jar`, compose's `CUSTOM_SERVER`) is hashed again before it replaces the old one.
- **Mods are checked against it.** Each build bundles its own NeoForge version. If a mod's required `neoforge` `versionRange` doesn't accept that version (for example Create needs 21.1.152+, and Arclight 1.0.0 ships 21.1.117), the build is refused. Ticking "install it anyway" overrides that.
- **Now or at the next restart.** "Now" warns players, saves, stops the server, swaps the jar and starts it again. The job then waits up to 15 minutes for RCON to answer, because the first start also installs the new NeoForge, which downloads its libraries. "At the next restart" queues the update like a queued season end. It runs at the next scheduled restart or Restart, or at a Stop, which leaves the server down; scheduled warnings in chat say so. A queued season end goes first, and the update waits for the restart after it.
- **Nothing is lost.** The replaced jar is kept in `SOFTWARE_DIR/backups/` (the last 5), outside the server directory and the website. Any of them can be installed the same way: that is the rollback. If the update fails before the new jar is in place, the server is started again on the old one.
- **One thing at a time.** An update is refused while a season is being ended. While an update runs, power actions, scheduled restarts and season ends are refused.
- Installing needs the account's password and is panel-only (`X-RD-Panel`). Downloads, installs, rollbacks and cancellations are recorded in the console audit log (kind `software`), refusals included.

### Scheduled restarts
The API restarts the server every day at set times (`src/src/console/schedule.rs`), set under the Console's power buttons (`console.power` to change, `console.view` to see). Times are in a named time zone (e.g. `Europe/Bucharest`), so a 04:00 restart stays at 04:00 across daylight saving changes. Players are warned in chat 15 minutes, 5 minutes, 1 minute and 10 seconds before. A restart is skipped if the server isn't running or a season is being ended. A time missed while the API was down is not made up. The schedule is kept in `RESTART_SCHEDULE_PATH`, and each restart goes through the same path as the Console's Restart button, audit log included.

ServerSideUtils reads the season number and theme from `plugins/ServerSideUtils/season-override.json` on start-up, falling back to the defaults in its `Main.java` if the file is missing or invalid, so a new season needs no plugin rebuild.

## Account email and password resets
Accounts can hold one email address, used to send password reset links (`src/src/routes/auth/email.rs`, `src/src/email.rs`). Mail goes out through the [Gmail API](https://developers.google.com/gmail/api/reference/rest/v1/users.messages/send), sent as one Google account.

- **Only confirmed addresses count.** `users.email` holds an address only once its owner has opened a link sent to it (or Google has vouched for it). Until then it waits in `email_tokens`. This matters beyond resets: a Google sign-in is linked to an existing account by matching *confirmed* addresses, so storing a typed-in one would let whoever owns that inbox into the account.
- **Changing or removing the address needs the current password**, when the account has one, so a stolen session cannot swap in the thief's inbox.
- **Links are single-use and short-lived**: 24 hours to confirm an address, 30 minutes to reset a password. Only their SHA-256 is stored. A reset link stops working if the account's address changes after it was sent, and every outstanding reset link (emailed or admin-generated) is dropped when the password changes.
- **Nothing leaks whether an account exists.** `POST /api/password/forgot` gives the same answer for every username or address and sends in the background. Asking to add an address another account holds sends that inbox a note instead of a link, and the requester sees the usual reply.
- **Limits**: one link of each kind per account per minute and five per hour, plus 40 emails per 10 minutes across the whole server.
- **Notices** go to the old address when the address changes or is removed, and to the account's address when its password changes.
- Google sign-ups store Google's address with Google's verified flag. A returning Google sign-in fills in a confirmed address for an account that has none.

| Route | Session | |
|---|---|---|
| `POST /api/register` | no | Optional `email`: sends a confirmation link, like adding it later. The reply's `emailStatus` is `sent`, `not_sent` or `unavailable`; registration succeeds either way, but a malformed address is refused with `400` before the account is created |
| `GET /api/account/settings` | yes | What the settings page shows |
| `POST /api/account/email` | yes | `{email, password}`: send a confirmation link |
| `DELETE /api/account/email` | yes | `{password}`: remove the address |
| `POST /api/account/email/verify` | no | `{token}`: the link's token proves it |
| `POST /api/change-password` | yes | `{currentPassword, newPassword}` |
| `POST /api/password/forgot` | no | `{identifier}`: username or address |
| `POST /api/password/reset` | no | `{token, newPassword}` |
| `POST /api/account/sessions/revoke` | yes | Sign out everywhere |
| `POST /api/auth/oauth/google/link` | yes | `{password, returnTo}`: start linking Google; answers `{url}` |
| `DELETE /api/account/google` | yes | `{password}`: unlink Google |

New passwords need at least 8 characters, and at most 72 bytes (bcrypt ignores the rest).

**Admin resets.** Staff with `users.reset_password` click **Generate Password Reset** in the admin panel (`/api/admin/gen-pwd-reset`). If the account has a verified address, the server emails it the ordinary reset link (same per-account limits) and the panel just says where it went. **Fallback:** only when that is impossible (no verified address, email not configured, or the send failed) does it return a one-time link for staff to pass on by hand; the panel shows it with the reason, and the reset page redeems it through `/api/forgot-password`.

**Setup.** Enable the Gmail API in the Google Cloud project, authorise the sending account once with the `https://www.googleapis.com/auth/gmail.send` scope, and add its refresh token as the `GMAIL_REFRESH_TOKEN` repository secret. `GMAIL_CLIENT_ID` / `GMAIL_CLIENT_SECRET` name the OAuth client that issued it and default to the Google sign-in client. Set the `EMAIL_FROM` repository *variable* (`gh variable set EMAIL_FROM`; the account's address or one of its verified "Send mail as" aliases, e.g. `RainDrippy <mailer@gmail.com>`); `PUBLIC_SITE_URL` sets the base of the links. With any of these missing, email is off and the routes answer `503` instead of pretending to send. A consent screen left in "Testing" makes Google expire the refresh token after 7 days.

## Sessions
A session is a signed JWT in the `userToken` cookie (`src/src/middleware/auth.rs`). It ends when:

- **it expires**, 7 days after sign-in. Tokens without an expiry are refused.
- **the account's sessions are revoked.** Each token carries the account's `session_version` from when it was issued, and `authenticate()` refuses it once `users.session_version` has moved on. The number goes up when the password is changed or reset (by email, by an admin-generated link, or through the old `/reset-password`), and on **Sign out everywhere**. Changing the password while signed in gives that device a fresh session, so only the others are signed out.

Every place that accepts the cookie goes through `authenticate()`: `AuthUser`, `OptionalAuthUser`, `Principal`/`Require<P>`, the dashboard pages, `/validate` (which the AI group chat server asks), `/profile`, `/account-status` and `/refresh-token`. `decode_jwt()` checks the signature and expiry only, so on its own it is not enough to accept a session.

## Linking Google to an existing account
A signed-in account can link Google from its settings, then sign in with either.

- Linking starts with a POST that needs the current password (when the account has one): it adds a way in, so a stolen session alone must not be able to add the thief's Google account. Being a POST, another site cannot start it.
- Google's callback finishes the link only if the browser is still signed in as the account that started it. A Google account already linked elsewhere is refused. If the account has no confirmed email address, it takes Google's verified one.
- Either way it ends on the settings page that started it (`?google=linked|taken|already|cancelled|session|error`); only the two built-in settings pages are possible destinations.
- Unlinking needs the password, and is refused for an account whose only way in is Google.

Accounts are also still linked automatically on Google sign-in when Google's verified address matches a confirmed address on the account.

## MCP server (AI assistants)
`POST /api/mcp` is an [MCP](https://modelcontextprotocol.io) server, so an assistant such as Claude can read what the admin panel shows: server health, who is online, the console log and audit trail, seasons, polls, accounts and site status (`src/src/mcp/`, `src/src/routes/mcp.rs`). It speaks the Streamable HTTP transport (protocol versions `2025-03-26` to `2025-11-25`) and answers with plain JSON; it keeps no sessions and opens no stream.

- **Read-only, on purpose.** Every tool calls the same handler the panel does, behind the same permission check, and none can run a command, change a setting or touch an account. The console log carries player chat, which is text an attacker writes. An assistant reading it must not hold a tool that acts on the server, so none exists.
- **Off by default.** It answers only when `MCP_ENABLED=true` (the `MCP_ENABLED` repository variable, `gh variable set MCP_ENABLED --body true`). While it is off, `/api/mcp` is a 404 and no tokens can be made.
- **Personal access tokens, made in the panel's AI Access tab.** Making one needs the `mcp.access` permission (not in any starter role) and your password, when the account has one. Each token holds a list of permissions you tick from those you hold, and lasts 7, 30 or 90 days. It is `rdmcp_` plus 256 random bits, shown once; only its SHA-256 is stored. At most 10 per account.
- **A token is a ceiling, not a grant.** Every request intersects the token's list with what the account holds *at that moment*. Taking a role away narrows the token at once, and taking `mcp.access` away stops it. A token is never a superuser, even an admin's. It also stops when it expires, when it is revoked, and when the account's password changes or it signs out everywhere (the same `session_version` sessions use).
- **Credentials don't cross.** `/api/mcp` reads only `Authorization: Bearer`, never the session cookie, so a web page cannot use a signed-in browser to call it. The token-management routes read only the cookie (and need the `X-RD-Panel` header), so a leaked token cannot mint a replacement.
- **Web pages are refused.** Any request with an `Origin` header is refused unless that origin is in `MCP_ALLOWED_ORIGINS`, which is empty by default. MCP clients don't send one, and refusing pages is what stops DNS rebinding.
- **What a tool returns leaves the server.** It goes to whichever AI service the assistant runs on, so give each token only the permissions that service should see.
- **Bounded and audited.** 120 requests a minute per token, 64 KiB per message, 256 KiB per result. Every tool call is written to `mcp_audit` before it runs (refusals included) and shown in the AI Access tab. Making and revoking tokens is in the access audit trail on the Roles tab.

| Tool | Needs |
|---|---|
| `whoami`, `get_current_season`, `get_site_status` | a valid token |
| `get_server_stats`, `get_online_players`, `list_players`, `read_console_log`, `get_console_audit` | `console.view` |
| `list_season_archives`, `get_season_archive` | `season.archives` |
| `list_polls` | `polls.manage` |
| `list_users`, `get_moderation_list` | `users.view` |

**Connecting.** The AI Access tab shows the command once the token is made, e.g. for Claude Code:

```sh
claude mcp add --transport http raindrippy https://<api host>/api/mcp --header "Authorization: Bearer rdmcp_…"
```

The chat app's AI (`ai_gc_app_RD`) connects through its agent's `mcp.json`, with the token in the agent's env file and the server limited to chosen encrypted rooms. See "Tools from RainDrippy" in that repository's README.

| Route | Credential | |
|---|---|---|
| `POST /api/mcp` | token | One JSON-RPC message: `initialize`, `ping`, `tools/list`, `tools/call` |
| `GET /api/account/mcp` | session | Your tokens, what a new one could hold, and whether MCP is on |
| `POST /api/account/mcp/tokens` | session + `mcp.access` | `{name, permissions, expiresInDays, password}`: answers with the token, once |
| `DELETE /api/account/mcp/tokens/{id}` | session | Revoke one of your tokens |
| `GET /api/account/mcp/activity` | session | The tools your tokens called |

## Project pages
Players with project access upload web pages that nginx serves from `/raindrippy/projects/public/` (`src/src/routes/projects.rs`). On the same origin as the site, a page's scripts could call the API as whoever opens it, staff included. **nginx must serve that folder with `Content-Security-Policy: sandbox …` (without `allow-same-origin`)**, which puts each page in its own origin; the site's nginx config (kept privately) does this in its projects location, with `^~` so the static-asset regex can't serve project files without it. Pages keep scripts, forms and popups but have no cookies or localStorage.

## Deployment
Locally, you need to create a `.env` file (see the structure of the env example file) in the src folder & run `cargo run`.
For production purposes, we use a GitHub actions workflow that builds the Docker image, pushes it to GHCR and uploads & updates it to our server.

---

*Maintained by RainDrippy*

## Apple silicon release

Run `bash scripts/build-macos.sh` on an ARM64 Mac with stable Rust and the Xcode command line tools to create `api-rd-macos-arm64.tar.gz`. The Apple silicon build workflow also publishes this archive on main pushes and manual runs. Extract it with `tar -xzf api-rd-macos-arm64.tar.gz` in a fresh directory. Linux Docker deployment remains independent.

The archive includes api-rd, mc-control and the private pages. Set PRIVATE_DIR to the extracted private directory. See [Minecraft setup](deploy/macos/README.md) for Java and launchd.
