# Shelter Authentication (`treat-auth` + GitHub OAuth2)

Shelter authenticates web users with `treat-auth` using **GitHub OAuth2** (`Provider::oauth2`) and **server-backed sessions** (`ServerSessions` + `SqlStore` on Shelter's shared SQLite database).

## Environment Variables & CLI Flags

| CLI Flag | Env Var | Default | Description |
| :--- | :--- | :--- | :--- |
| `--origin` | `SHELTER_ORIGIN` | `http://127.0.0.1:7070` | Public origin used to build the GitHub OAuth redirect URI (`<origin>/sign-in/github/callback`). |
| `--auth-key` | `SHELTER_AUTH_KEY` | `<data>/auth.key` | 64-character hex (32-byte) master key for `treat-auth`. If omitted, Shelter generates and persists one in `<data>/auth.key` (`0600`). |
| `--github-client-id` | `GITHUB_CLIENT_ID` | *(none)* | GitHub OAuth App Client ID. If unset, GitHub sign-in is disabled. |
| `--github-client-secret` | `GITHUB_CLIENT_SECRET` | *(none)* | GitHub OAuth App Client Secret. |
| `--admin-github-logins` | `SHELTER_ADMIN_GITHUB_LOGINS` | `""` | Comma-separated GitHub usernames (case-insensitive, optional `@` prefix) granted initial server admin access. |

### GitHub OAuth App Setup (Local Dev)
1. Create a GitHub OAuth App in **GitHub Settings $\rightarrow$ Developer settings $\rightarrow$ OAuth Apps**.
2. Set **Authorization callback URL** to `<SHELTER_ORIGIN>/sign-in/github/callback` (e.g. `http://localhost:3000/sign-in/github/callback` under `npm run dev`).
3. Export `SHELTER_ORIGIN`, `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`, and `SHELTER_ADMIN_GITHUB_LOGINS=<your-github-username>` before starting the server.

Development only: in a debug build, `SHELTER_DEV_GITHUB_URL=<base URL>` makes the server sign in through a mock GitHub at that URL instead of github.com (`GitHubEndpoints::from_env`, which logs a warning when it applies), for visual checks of signed-in pages ([visual-checks.md](visual-checks.md)). Release builds ignore it.

## Invite-Only Access & Server Admins

- **Identity gate (`ShelterUsers::allow`):** New sign-ups (`Action::SignUp`) look up the GitHub user's current `login` by numeric GitHub user ID (`GET /user/{id}`) and admit the account only if `login` is in `SHELTER_ADMIN_GITHUB_LOGINS` or has an unaccepted row in `server_invites`. All other sign-ups fail with `403 refused`.
- **Profile & email sync (`sync_github_profile`):** After GitHub sign-in, Shelter refreshes the username, avatar and private email. It imports display name and bio until the user customizes them in Shelter. The email is the profile's public email, else the primary verified address, else another verified one, else `{github_id}+{login}@users.noreply.github.com`. Unverified addresses are never used: `users.email` is unique, so another account could otherwise claim an address and break the owner's sign-in.
- **Admin invite UI:** `/admin/invites` lists pending invitations and server members. Server admins can invite by GitHub username (inviting an invited username again keeps the first invite) or revoke pending invitations. The route and its `contributor_admin`, `create_invite`, and `revoke_invite` RPCs require `Admin`.

## Guard Conventions (`src/server/auth.rs`)

| Guard / Extractor | `impl Guard` | Behavior |
| :--- | :--- | :--- |
| `SignedIn` | Yes | Requires a valid full `treat-auth` session. Redirects page/form requests to `/sign-in`; returns `401` on native handlers. |
| `Admin` | Yes | Requires `SignedIn` **and** `user.is_admin == true`, else `403 refused`. |
| `Visitor` | No | Wraps `MaybeSignedIn`; never rejects (used on `/sign-in` to redirect already signed-in visitors to `/`). |
| `ApiCaller` | Yes | Wraps `Caller`: a cookie session, or a bearer API token when the request has an `Authorization` header (the cookie is then not read). Guards the REST API under `/api/v1/*` (reads and writes). `401` on failure. |
| `ProtocolCaller` | Yes | The required caller of every `/api/shelter/v1/*` route (GET, POST, PATCH, DELETE; D1 in [proposals.md](proposals.md)). `Authorization: Bearer <token>` goes through `treat-auth`'s `Bearer` extractor (API tokens, sign-in throttle); `Authorization: Basic …` whose password is an API token (user name ignored) goes through `auth::token_user`. No credentials, another scheme, an unreadable header, or a wrong/ended/revoked token: `401` (protocol code `unauthorized`); `treat-auth` refusals keep their status (`403 forbidden`, `429 rate_limited`). Cookies are not read. `.0` is the `user::Model`. |

All protected web RPCs (`overview`, `all_projects`, `current_user`, etc.) take `Extract<SignedIn>` or `Extract<Admin>` directly (per Treat DR-20). Only `/healthz`, `/sign-in`, `/sign-in/github/callback`, and the device endpoints stay anonymous; the protocol and Git Smart HTTP need an API token.

## Callers of the Protocol and REST API

- **Protocol** (`src/routes/api/shelter/v1/**`): every route extracts `ProtocolCaller`. `api::project_post(state, rest, params, body, &caller)`, `project_patch(…, &caller)`, and `project_delete(…, &caller)` authorize: a create needs the path's owner segment to equal `caller.username` or a server admin (`403 forbidden`) and mirrors the row with `owner_id = caller`; PATCH and DELETE need `projects::can_maintain` (`403 forbidden`), and a move to another owner segment also follows the create rule. A push is logged as `user` in the `push` span; its `PushContext` comes from the database (`proposals::access::push_context`): the caller may move the `pr-N` refs of anonymous proposals they authored, or all of them as a maintainer, and `PushContext::trunk` carries the default-bookmark rules (`may_push` = `trunk_moved_by_admin_push` && `projects::project_admin`; `require_signed`, `no_conflicts`, and the `signing::KeyRing` loaded only when signing is required). `push::publish` with `Authority::Protocol` refuses a default-bookmark create/move/delete without `may_push` (`403 forbidden`, message names "the default bookmark {name}") and a move whose landing commits lack a verified signature or are conflicted (`409 trunk_rule`, message names the bookmark and the commit IDs). After an accepted push the proposal indexer runs with the caller as the actor of the operation it wrote.
- **Git Smart HTTP** (`git_http::serve`, the route middleware of `src/routes/[owner]/[project]/middleware.rs`, under whose catch-all page the Git paths fall): runs `ProtocolCaller` on the request context, so Bearer tokens get `treat-auth`'s sign-in throttle as on the protocol routes; a refusal keeps its status and error record, and a `401` also carries `WWW-Authenticate: Basic realm="Shelter"`. Any authenticated user may read every project.
- **`auth::token_user`** hashes a token (SHA-256, `ApiTokenKey`) and reads `treat-auth`'s `AuthStore::api_token` through `AuthRuntime::tokens` (a `SqlStore` on the shared pool), which already drops tokens of banned users and old token versions, then loads the `users` row. `treat-auth` exposes no public way to authenticate a raw token outside a `RequestContext`, hence this path for Basic and Git.
- **REST** (`src/routes/api/v1/projects/[...rest]/{get,post,patch,put,delete}.rs`) extract `ApiCaller` and call `rest::project_get` / `project_post` / `project_patch` / `project_put` / `project_delete` with the caller's `user::Model` (a read's caller is the viewer of proposal merge gates). `rest::write` checks the project path, reads a JSON body of at most `rest::MAX_JSON_BODY` (1 MiB; `413 too_large`, `400 bad_json`, empty = `null`), finds the project (`404 project_not_found`), and dispatches on the resource: the proposal writes of [proposals.md](proposals.md) (P4), else `404 not_found`.
- **Role checks:** `projects::can_maintain(db, project_id, user)` is true for a server admin, the project's owner, or an `admin`/`maintainer` collaborator whose invite is accepted; `projects::project_admin` likewise with `admin` collaborators only. A subproject, such as a wiki, has the owner and collaborators of its parent (`projects::governing`), and the entity refuses to save a collaborator of its own. RPCs (`project_header`), REST, protocol writes, and push share them. Changing the default bookmark or a trunk rule needs `project_admin` everywhere, so a maintainer cannot route around the trunk rules: protocol `project_patch` refuses a changed `default_bookmark` (`403 forbidden`, an unchanged one is dropped from the update), and `settings::apply_settings` compares the form with the rules in force (`projects::merge_rules`) and refuses a changed trunk bookmark or policy column (`403`), while a description-only save still works. The rules of a subproject are its parent's, so changing one there fails for everyone (`400`). `general_settings` gives `can_edit_trunk`, and the settings form renders those controls disabled with hidden inputs of the stored values when it is false.

## API Tokens (`src/server/tokens.rs`)

`treat-auth` keeps API tokens in its auth store as SHA-256 hashes, tied to the user's token version: a ban or a password reset (which change it), the token's expiry, or a revocation ends them; signing out of sessions does not. A token is a 64-hex-digit secret sent as `Authorization: Bearer <token>`; `shl auth login` stores it. A token needs a `treat_auth_accounts` row, so its user must have signed in once.

- **RPCs** (`SignedIn`): `api_tokens()` lists live manually issued tokens; `cli_sessions()` lists live device sign-ins created by `shl auth login`. The form action `create_api_token` (`CreateApiTokenForm { name }`, 1–100 characters after trimming, else a field issue on `name`) shows the token once, valid 90 days, and needs a fresh session (else `reauth-required`); the form action `revoke_api_token` (`RevokeApiTokenForm { key }`) revokes either kind and returns whether the user had it.
- **Server subcommand** (operators, beside `prune` and `unpin`): `shelter-server token create --user <github-login> [--name N]` prints the token once on stdout (90 days); `token list --user <login>` prints key, name, creation, and end; `token revoke --user <login> <key>`. Logins compare case-insensitively, with an optional `@`; a login that matches several users (`Alice` and `alice`) fails instead of picking one.

## App Shell

Signed-in pages render inside the app shell (`src/components/shell`), which takes the viewer from `$/viewer` (`shell_viewer`, `SignedIn`-guarded: name, avatar, `is_admin`, and the counts of the viewer's open proposals and assigned issues):

- `src/routes/layout.tsx` wraps every page except `/sign-in` and the project pages in the site shell; `src/routes/[...rest]/layout.tsx` wraps the project pages in the project shell. Both read the viewer, so a signed-out visitor goes to `/sign-in`. The 404 pages render inside a shell too: the project shell for an unknown page of a project, the site shell otherwise (`src/routes/not-found.tsx` adds it for a path that names no project).
- The avatar menu (and the ☰ sheet on phones) holds the account links, **Invite contributors** (`/admin/invites`) for server admins, and **Sign out**, which submits `sign_out` through one form that `AccountProvider` keeps mounted. It asks first if a tab of the browser has unsaved text of a wiki page, which signing out deletes ([embedded-subprojects.md](embedded-subprojects.md#editing-on-the-web)).
  The desktop header uses a 36px avatar inside the 40px account button; the menu and phone sheet keep the default avatar size.
- The document reserves a right-side gutter for classic scrollbars to keep the header in place across navigation. Header dropdown triggers use the same pointer cursor as other shared `Button` controls.
- `project_header` (`SignedIn`) also gives `can_maintain`: a server admin, the project's owner, or an `admin`/`maintainer` collaborator whose invite is accepted. It shows **Project settings** in the ••• menu.
- `src/routes/sign-in/page.tsx` stays a standalone centered card without a header (Figma `165:1642`).

## CLI Device Sign-In (`src/server/device.rs`)

`shl auth login` signs in through `treat-auth`'s RFC 8628 device authorization grant (root `Cargo.toml` turns on its `device` feature). `build_auth` registers the device client `shl` (display name **Shelter CLI**, one allowed scope `api`) with the verification page `/device`. An approval issues an ordinary API token (named "Shelter CLI", 90 days) that `ApiCaller` and the protocol caller accept like a token of `create_api_token`; Shelter's guards read no scopes, so the scope only names the access.

- **Native routes:** `POST /api/device/code` (`src/routes/api/device/code/post.rs`, `device().authorize`) takes urlencoded `client_id=shl[&scope=api]` and answers the RFC 8628 JSON (`device_code`, `user_code` as `XXXX-XXXX`, `verification_uri`, `verification_uri_complete` = `<origin>/device?user_code=…`, `expires_in` 600, `interval` 5). `POST /api/device/token` (`…/token/post.rs`, `device().token`) takes `grant_type=urn:ietf:params:oauth:grant-type:device_code&device_code=…&client_id=shl` and answers the token (`access_token`, `token_type` `Bearer`) once, else `authorization_pending`, `slow_down`, `access_denied`, `expired_token`, `invalid_grant`. Both send `Cache-Control: no-store`, read no cookie, and count in the sign-in throttle (429 + `Retry-After`).
- **Route middleware** (`src/routes/device/middleware.rs`, extracts `Visitor`): a signed-out visitor goes to `/sign-in?next=/device?user_code=…` (the code reduced to ASCII letters, digits, `-`). A `GET`/`HEAD` with `user_code` and a fresh session counts the entry once (`device().enter`, `rate-limited` when throttled) before the render; a stale session skips it.
- **RPCs** (`SignedIn`): `device_session_fresh()` (render only) tells whether the session is fresh; when not, the page shows **Confirm it's you** with the GitHub sign-in form whose `next` returns to the code. `pending_device(user_code)` (render only, counts nothing) gives `Option<PendingDeviceView { client_name, scopes, user_code, expires_at }>` (`None` for a wrong, used, decided, or expired code; `reauth-required` for a stale session). `approve_device` / `deny_device` (`#[treat::rpc(browser)]`, form `{ user_code }`) decide and redirect to `/device?decision=approved|denied`, which tells the user to return to the terminal; a bad code fails with `user-code-failed`.
- **`/sign-in`** honors `?next=<local path>` (one leading `/`, not `//` or `/\`): it passes it to `start_github_sign_in`, and redirects an already signed-in visitor there.

## Account Settings (`/settings`)

One page in the site shell (`src/components/account-settings.tsx`), linked from the avatar menu and phone sheet. Each section is its own card; the sidebar (`SettingsNav`, `src/components/settings-nav.tsx`, shared with project settings) smooth-scrolls to `#profile` (Account), `#api-tokens` (Keys & access tokens), and `#browser-sessions` (Sessions), and marks the group in view. `siteLinks.keys` and `siteLinks.sessions` are those anchors. The Profile title carries a `Server admin` or `Member` badge.

- **Profile** and **Command line**: edit your Shelter display name and bio, see the GitHub-synced username and private email, and copy the `shl auth login` command.
  Signed-in members can visit `/@<username>` to see a contributor’s maintained projects, authored proposals, and recent activity. Email and signing key details are not shown there.
- **API tokens** (`src/components/account-keys.tsx`) lists `api_tokens`, creates with the `create_api_token` form (`useForm`) and shows the token once in a copy `Snippet`, revokes each token with a `revoke_api_token` form; a `reauth-required` failure swaps the create form for a GitHub sign-in that returns to the keys section. **Signing keys** lists `signing_keys`, adds with `add_signing_key` (title + OpenSSH public key), removes with `remove_signing_key` (`$/signing_keys`), shows type and `SHA256:` fingerprint, and gives the jj setup (`signing.backend ssh`, `signing.key`, `signing.behavior own` or `git.sign-on-push true`) or `shl key add`.
- **Browser sessions** lists active web sign-ins and marks the current browser. **Sign out** ends the selected browser session; signing out this browser returns to `/sign-in`. **CLI sessions** lists live `shl auth login` sign-ins by token label and short identifier. Its **Sign out** revokes only the selected device token. Neither section signs you out of the other.
