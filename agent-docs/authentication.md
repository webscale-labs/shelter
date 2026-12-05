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

## Invite-Only Access & Server Admins

- **Identity gate (`ShelterUsers::allow`):** New sign-ups (`Action::SignUp`) look up the GitHub user's current `login` by numeric GitHub user ID (`GET /user/{id}`) and admit the account only if `login` is in `SHELTER_ADMIN_GITHUB_LOGINS` or has an unaccepted row in `server_invites`. All other sign-ups fail with `403 refused`.
- **Profile & email sync (`sync_github_profile`):** Immediately after `provider.callback(...)`, Shelter uses the stored encrypted OAuth token (`read:user`, `user:email`) to fetch `GET /user` and (when `email` is null) `GET /user/emails`, preferring the primary verified email and falling back to `{github_id}+{login}@users.noreply.github.com`. It updates `users` (`username`, `display_name`, `avatar_url`, `bio`, `email`, `is_admin`) and marks any matching `server_invites` row as accepted.
- **Admin invite UI:** Server admins can manage contributor invites at `/admin/invites` (guarded by `Admin` route middleware and `Admin`-guarded RPCs `list_invites`, `create_invite`, `revoke_invite`).

## Guard Conventions (`src/server/auth.rs`)

| Guard / Extractor | `impl Guard` | Behavior |
| :--- | :--- | :--- |
| `SignedIn` | Yes | Requires a valid full `treat-auth` session. Redirects page/form requests to `/sign-in`; returns `401` on native handlers. |
| `Admin` | Yes | Requires `SignedIn` **and** `user.is_admin == true`, else `403 refused`. |
| `Visitor` | No | Wraps `MaybeSignedIn`; never rejects (used on `/sign-in` to redirect already signed-in visitors to `/`). |
| `ApiCaller` | Yes | Wraps `Caller`: a cookie session, or a bearer API token when the request has an `Authorization` header (the cookie is then not read). Guards the REST API under `/api/v1/*` (reads and writes). `401` on failure. |
| `MaybeApiCaller` | No | The optional caller of `/api/shelter/v1/*` POSTs (D1 in [proposals.md](proposals.md)): `None` without an `Authorization: Bearer …` header (also for `Basic` credentials meant for an authenticating proxy); with one, it must authenticate like `ApiCaller`, else `401` (protocol code `unauthorized`). `into_user()` gives `Option<user::Model>`. |

All protected web RPCs (`overview`, `all_projects`, `current_user`, etc.) take `Extract<SignedIn>` or `Extract<Admin>` directly (per Treat DR-20). `/healthz`, `/sign-in`, `/sign-in/github/callback`, the protocol's GETs, PATCH and DELETE, and Git HTTP routes stay anonymous.

## Callers of the Protocol and REST API

- **Protocol POSTs** (`src/routes/api/shelter/v1/projects/[...rest]/post.rs`) extract `MaybeApiCaller` and hand `caller: Option<user::Model>` to `api::project_post(state, rest, params, body, caller)`, which hands it to the push (logged as `user` in the `push` span). The push's `PushContext` comes from the database (`proposals::access::push_context`): the caller may move the `pr-N` refs of anonymous proposals they authored, or all of them as a maintainer; an anonymous caller none. Bookmark and tag pushes do not check the caller yet (D1). After an accepted push the proposal indexer runs with the caller as the actor of the operation it wrote.
- **REST** (`src/routes/api/v1/projects/[...rest]/{get,post,patch,put,delete}.rs`) extract `ApiCaller` and call `rest::project_get` / `project_post` / `project_patch` / `project_put` / `project_delete` with the caller's `user::Model` (a read's caller is the viewer of proposal merge gates). `rest::write` checks the project path, reads a JSON body of at most `rest::MAX_JSON_BODY` (1 MiB; `413 too_large`, `400 bad_json`, empty = `null`), finds the project (`404 project_not_found`), and dispatches on the resource: the proposal writes of [proposals.md](proposals.md) (P4), else `404 not_found`.
- **Role check:** `projects::can_maintain(db, project_id, user)` is true for a server admin, the project's owner, or an `admin`/`maintainer` collaborator whose invite is accepted. RPCs (`project_header`), REST, and push share it.

## API Tokens (`src/server/tokens.rs`)

`treat-auth` keeps API tokens in its auth store as SHA-256 hashes, tied to the user's token version: a ban or a password reset (which change it), the token's expiry, or a revocation ends them; signing out of sessions does not. A token is a 64-hex-digit secret sent as `Authorization: Bearer <token>`; `shl auth login` stores it. A token needs a `treat_auth_accounts` row, so its user must have signed in once.

- **RPCs** (`#[treat::rpc(browser)]`, `SignedIn`): `api_tokens()` lists the user's live tokens (`ApiTokenSummary`: `key`, `name`, `created_at`, `expires_at`); `create_api_token(name)` returns `CreatedApiToken { token, summary }` (`token` is `#[form(sensitive)]`), the token shown only then, valid 90 days, and needs a fresh session (else `reauth-required`); `revoke_api_token(key)` returns whether the user had it.
- **Server subcommand** (operators, beside `prune` and `unpin`): `shelter-server token create --user <github-login> [--name N]` prints the token once on stdout (90 days); `token list --user <login>` prints key, name, creation, and end; `token revoke --user <login> <key>`. Logins compare case-insensitively, with an optional `@`; a login that matches several users (`Alice` and `alice`) fails instead of picking one.

## App Shell

Signed-in pages render inside the app shell (`src/components/shell`), which takes the viewer from `$/viewer` (`shell_viewer`, `SignedIn`-guarded: name, avatar, `is_admin`, and the counts of the viewer's open proposals and assigned issues):

- `src/routes/layout.tsx` wraps every page except `/sign-in` and the project pages in the site shell; `src/routes/[...rest]/layout.tsx` wraps the project pages in the project shell. Both read the viewer, so a signed-out visitor goes to `/sign-in`. The 404 pages render inside a shell too: the project shell for an unknown page of a project, the site shell otherwise (`src/routes/not-found.tsx` adds it for a path that names no project).
- The avatar menu (and the ☰ sheet on phones) holds the account links, **Invite contributors** (`/admin/invites`) for server admins, and **Sign out**, which submits `sign_out` through one form that `AccountProvider` keeps mounted.
- `project_header` (`SignedIn`) also gives `can_maintain`: a server admin, the project's owner, or an `admin`/`maintainer` collaborator whose invite is accepted. It shows **Project settings** in the ••• menu.
- `src/routes/sign-in/page.tsx` stays a standalone centered card without a header (Figma `165:1642`).

