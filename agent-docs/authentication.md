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
| `ApiCaller` | Yes | Wraps `Caller` (cookie session **or** bearer API token) for upcoming `shelter-cli` auth on `/api/v1/*`. |

All protected web RPCs (`overview`, `all_projects`, `current_user`, etc.) take `Extract<SignedIn>` or `Extract<Admin>` directly (per Treat DR-20). `/healthz`, `/sign-in`, `/sign-in/github/callback`, `/api/v1/*`, and Git HTTP routes remain accessible without a browser session until CLI token auth is wired up.

## Shared UI Shell Follow-Up (`TODO(shared-ui-shell)`)

The current auth/admin pages use temporary inline `<header>` chrome and Dogwoman UI primitives from `src/components/ui/`. When the shared app shell / header component library is added, grep for `TODO(shared-ui-shell)` to swap them cleanly:

- `src/routes/page.tsx` — replace placeholder `<header>` with shared site header (user avatar dropdown + admin invites link + sign-out).
- `src/routes/admin/invites/page.tsx` — replace placeholder `<header>` with shared site header.
- `src/routes/sign-in/page.tsx` — standalone centered card (no site header per Figma `165:1642`); update if shared auth/brand primitives are added.
- `src/components/sign-out-button.tsx`, `src/components/github-sign-in-form.tsx`, `src/components/admin-invites.tsx` — form components using `@/components/ui/*`.

