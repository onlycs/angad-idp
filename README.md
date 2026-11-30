# Angad IdP

A lightweight, self-hosted identity provider for a small group of users and apps. It handles user management, invites, per-app access and OIDC client registration. Login itself (sessions, 2FA, OIDC tokens) is left to [Authelia](https://www.authelia.com/), with an LDAP bridge between the two. Postgres is the single source of truth.

The aim is a fast setup that's cheap to run and offers both LDAP and OIDC, without the weight of a full identity platform.

The backend, the LDAP bridge and the web UI share one Rust protocol crate and talk over [transit](https://codeberg.org/tendulkar/transit), a typed RPC system. The crate compiles to WASM for the browser and to native bindings for Go.

## Features

- **Users & invites**: users can only join through an invite. An invite carries a set of application memberships, and a membership can be admin or not. Invites are emailed over SMTP.
- **Applications**: each app has a slug, a name, a URL and optionally an OIDC client (redirect URIs, client secret, token endpoint auth method, PKCE). Whenever apps change, the server regenerates Authelia's `configuration.yml` and restarts Authelia through the Docker socket or the Kubernetes API.
- **LDAP**: a small Go LDAP server (`src-ldap`) that answers Authelia's bind and search requests by calling the API over transit. Postgres stays the single source of truth.
- **Integrations**: API keys with an access level, for machine clients. Authelia's own LDAP service account is one of these, created automatically.
- **Forgot password**: a reset flow protected by a Cloudflare Turnstile captcha. Passwords are checked with zxcvbn and Have I Been Pwned.
- **Mailing list**: the server watches an IMAP inbox. If a domain admin sends mail to it and the message passes DKIM, the server re-sends it to every user by BCC. Sending to `+invitees` (e.g. `mymailbox+invitees@mydomain.com`) adds invitees as well.

On first start the server creates the internal `idp` application and emails an admin invite to `INITIAL_ADMIN_EMAIL`.

## Screenshots

| Applications | Users & invites |
| :-: | :-: |
| ![Applications](docs/screenshots/applications.jpg) | ![Users and invites](docs/screenshots/users.jpg) |
| **Integrations** | **Account settings** |
| ![Integrations](docs/screenshots/integrations.jpg) | ![Account settings](docs/screenshots/account.jpg) |
| **Forgot password** | |
| ![Forgot password](docs/screenshots/forgot-password.jpg) | |

## Layout

| Path          | What                                                                               |
| ------------- | ---------------------------------------------------------------------------------- |
| `src-proto/`  | Shared RPC protocol (Rust).                                                        |
| `src-idp/`    | The API server (Rust, tokio, sqlx/Postgres).                                       |
| `src-ldap/`   | LDAP bridge (Go)                                                                   |
| `src/`        | Web UI (SvelteKit 5, Carbon, Tailwind)                                             |
| `thirdparty/` | A pinned sqlx checkout with a patch for type inference on joins.                   |
| `.docker/`    | Caddyfile, Postgres init script and branding assets used by `docker-compose.yaml`. |

```
browser ──transit/wss──► idp-server ◄──transit/tls── idp-ldap ◄──LDAP── authelia
                            │                                              ▲
                            └── writes configuration.yml + restarts ───────┘
```

## Development

### Toolchain

Nix is the easiest way in (`direnv allow`, or `nix develop`). The flake provides:

- Rust nightly (pinned in `rust-toolchain.toml`) with the `wasm32-unknown-unknown` target
- `sqlx-cli`, `wasm-pack`
- Go and a fork of [`uniffi-bindgen-go`](https://codeberg.org/tendulkar/uniffi-bindgen-go)
- Bun and Node
- A local Postgres instance in `.postgres/`, started automatically by the shell hook (user `angad`, database `auth`)

Without Nix you need to install all of these yourself.

### Building

```sh
make thirdparty   # fetch + patch sqlx (required before building the API)
bun install       # also runs `make wasm` via postinstall
```

| Target           | Does                                                                            |
| ---------------- | ------------------------------------------------------------------------------- |
| `make wasm`      | Build `src-proto` with wasm-pack and copy it into `src/wasm`                    |
| `make api`       | Build `src-idp` in release mode                                                 |
| `make ldap`      | Build `src-proto` natively, generate Go bindings, build `src-ldap/out/idp-ldap` |
| `make fmt`       | Prettier, `cargo fmt`, `go fmt`                                                 |
| `make precommit` | Regenerate `src-idp/.sqlx` (offline query metadata)                             |
| `make docker`    | `precommit` + `thirdparty`, then `docker compose build`                         |
| `make update`    | `cargo update` in both Rust crates                                              |

Frontend:

```sh
bun dev           # vite dev server on :5173
bun run check     # svelte-check
bun run build     # static build into ./build
```

Run `make precommit` whenever you change a SQL query. The Docker builds compile against the checked-in `.sqlx` metadata, not a live database.

Migrations in `src-idp/migrations/` run automatically when the server starts. Add new ones with `cargo sqlx migrate add <name>` from `src-idp/`.

### Running the stack

`docker-compose.yaml` brings up a local API server, the LDAP bridge, Authelia, Postgres, Redis and Caddy. Caddy sends `/api` to the server and everything else to the Vite dev server on the host, so run `bun dev` alongside it.

```sh
make docker
docker compose up
```

The compose file assumes dev certs at `/var/lib/acme/dev.angad.page` and the hostnames `idp.dev.angad.page` and `auth.dev.angad.page`. Change these for your own setup.

## Configuration

### API server (`src-idp`)

#### Listen Config

| Variable               | Required | Default        | Notes                            |
| ---------------------- | -------- | -------------- | -------------------------------- |
| `TLS_CERT` / `TLS_KEY` | yes      |                | PEM files for transit TLS        |
| `LISTEN_ADDRESS`       |          | `0.0.0.0`      |                                  |
| `TRANSIT_PORT`         |          | `23849`        | transit over TLS/TCP             |
| `WS_PORT`              |          | `80`           | transit over WebSocket (browser) |
| `WS_PATH`              |          | <empty string> |                                  |

#### Email

| Variable              | Required | Default         | Notes                           |
| --------------------- | -------- | --------------- | ------------------------------- |
| `SMTP_SERVER`         | yes      |                 |                                 |
| `SMTP_USERNAME`       | yes      |                 |                                 |
| `SMTP_PASSWORD`       | yes      |                 |                                 |
| `SMTP_FROM`           |          | `SMTP_USERNAME` | Must be an email address        |
| `IMAP_SERVER`         | yes      |                 | Port 993, implicit TLS          |
| `IMAP_USERNAME`       | yes      |                 |                                 |
| `IMAP_PASSWORD`       | yes      |                 |                                 |
| `INITIAL_ADMIN_EMAIL` | yes      |                 | Gets the bootstrap admin invite |

#### Connections

| Variable              | Required | Default | Notes                                        |
| --------------------- | -------- | ------- | -------------------------------------------- |
| `DATABASE_URL`        | yes      |         | Postgres connection string                   |
| `FRONTEND_URL`        | yes      |         | http(s) URL of the web UI                    |
| `AUTHELIA_URL`        | yes      |         | http(s) URL of Authelia                      |
| `AUTHELIA_CONFIG_DIR` | yes      |         | `configuration.yml` and signing keys go here |
| `AUTHELIA_CONTAINER`  | docker   |         | Container to restart after a config change   |
| `AUTHELIA_NAMESPACE`  | k8s      |         | Namespace of Authelia's deployment           |
| `AUTHELIA_DEPLOYMENT` | k8s      |         | Deployment to restart after a config change  |

#### Turnstile

| Variable           | Required | Default | Notes                         |
| ------------------ | -------- | ------- | ----------------------------- |
| `TURNSTILE_PUBLIC` | yes      |         | Cloudflare Turnstile site key |
| `TURNSTILE_SECRET` | yes      |         | Cloudflare Turnstile secret   |

Both the `docker` and `k8s` Cargo features are on by default. With both on, the server tries Kubernetes first and falls back to Docker, and the restart variables become optional.

### LDAP bridge (`src-ldap`)

| Variable          | Required | Default   | Notes                                          |
| ----------------- | -------- | --------- | ---------------------------------------------- |
| `LISTEN_ADDRESS`  |          | `0.0.0.0` |                                                |
| `LISTEN_PORT`     |          | `389`     |                                                |
| `TRANSIT_ADDRESS` | yes      |           | Address of the API server                      |
| `TRANSIT_PORT`    | yes      |           | Usually `23849`                                |
| `TRANSIT_SERVER`  | yes      |           | TLS server name to verify the API cert against |

The directory base DN is `dc=angad,dc=page`, with users under `ou=users` and groups under `ou=groups`. It only supports `Search` and `Bind`.

### Frontend

`API_URL` and `AUTHELIA_URL` are inlined at build time and exposed at runtime through `/config.json`.

### Compose, for development (`.env`)

`POSTGRES_USER`, `POSTGRES_PASSWORD`, `IDP_DB`, `DB_AUTHELIA`, `TZ`, plus Authelia's secrets (`AUTHELIA_SESSION_SECRET`, `AUTHELIA_STORAGE_ENCRYPTION_KEY`, `AUTHELIA_IDENTITY_PROVIDERS_OIDC_HMAC_SECRET`) and its SMTP notifier settings (`AUTHELIA_NOTIFIER_SMTP_*`). The server's own variables go in `src-idp/.env`.

## Artificial Intelligence

The first version (commit [`3072ae6`](https://codeberg.org/tendulkar/angad-idp/commit/3072ae681ae4a525123da28c3aeea6f36af8738a)) and everything prior was written entirely by hand. Afterwards, changes (and this README) were/will be partially or completely AI-assisted, as I have better things to do than to work on this for literally ever.

## License

[MPL-2.0](LICENSE)
