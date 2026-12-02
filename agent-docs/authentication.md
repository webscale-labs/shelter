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
| `ApiCaller` | Yes | Wraps `Caller` (cookie session **or** bearer API token) for upcoming `shelter-cli` auth on `/api/shelter/v1/*`. |

All protected web RPCs (`overview`, `all_projects`, `current_user`, etc.) take `Extract<SignedIn>` or `Extract<Admin>` directly (per Treat DR-20). `/healthz`, `/sign-in`, `/sign-in/github/callback`, `/api/shelter/v1/*`, and Git HTTP routes remain accessible without a browser session until CLI token auth is wired up.

## App Shell

Signed-in pages render inside the app shell (`src/components/shell`), which takes the viewer from `$/viewer` (`shell_viewer`, `SignedIn`-guarded: name, avatar, `is_admin`, and the counts of the viewer's open proposals and assigned issues):

- `src/routes/layout.tsx` wraps every page except `/sign-in` and the project pages in the site shell; `src/routes/[...rest]/layout.tsx` wraps the project pages in the project shell. Both read the viewer, so a signed-out visitor goes to `/sign-in`. The 404 pages render inside a shell too: the project shell for an unknown page of a project, the site shell otherwise (`src/routes/not-found.tsx` adds it for a path that names no project).
- The avatar menu (and the ☰ sheet on phones) holds the account links, **Invite contributors** (`/admin/invites`) for server admins, and **Sign out**, which submits `sign_out` through one form that `AccountProvider` keeps mounted.
- `project_header` (`SignedIn`) also gives `can_maintain`: a server admin, the project's owner, or an `admin`/`maintainer` collaborator whose invite is accepted. It shows **Project settings** in the ••• menu.
- `src/routes/sign-in/page.tsx` stays a standalone centered card without a header (Figma `165:1642`).

