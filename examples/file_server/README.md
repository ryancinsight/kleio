# Kleio file-server prototype

This is a local UI/API demonstration, not a secure file-storage service. The mounted API contains mock user and file responses, does not verify login passwords or session tokens, and accepts any correctly prefixed bearer header for its simulated protected routes. Do not store real or confidential files, credentials, or user data in the example. Do not deploy it. The mock server does not create a database or upload directory; those belong to the unfinished persistent storage implementation.

## Active routes

| Method and path | Current behavior |
| --- | --- |
| `GET /api/health` | Returns `OK` |
| `POST /api/auth/register` | Returns mock account metadata with a hashed password (not persisted by the route) |
| `POST /api/auth/login` | Returns a mock token, not authenticated against a stored account |
| `GET /api/files` | Returns synthetic file metadata after a bearer-header format check |
| `GET /api/files/:id` | Returns synthetic metadata for the supplied identifier |
| `GET /api/users/me` | Returns a fixed demo user's metadata |
| `GET /` and public static assets | Serves the UI from the `static` directory |

Raw upload serving at `/files/...` is deliberately unavailable. The old mount exposed uploaded files without authorization or owner checks. A future download endpoint must derive identity from a verified credential, check ownership or sharing permission against a qualified database schema, and stream the authorized file without exposing its storage path. Until that exists, file bytes must not be served via an alternative mount.

The upload, download, deletion, sharing and logout routes are not mounted. The buttons for those proposed actions are illustrative and will not complete the operations. The unused handler/auth variants, historical notes and storage schema describe earlier implementation efforts, not working or security-qualified features. Keep their code for separate migration and review rather than enabling potentially unsafe routes to remove compiler warnings.

## Scope and qualification

- `src/main.rs` assembles the active routes and binds only the local interface.
- `src/api.rs` contains the currently mounted mock API.
- `src/db.rs` contains the older, inactive database initialization; its text primary-key schema still needs a reviewed migration before durable reopening is claimed.
- `src/auth.rs`, `src/handlers.rs`, `src/handlers_v2.rs`, `src/minimal.rs`, `src/models.rs`, `src/test.rs` and `src/working.rs` contain prior alternative implementations, not mounted authenticated endpoints.
- `static/` is strictly public example content. Do not place private uploads or a symlink to them inside it.

The route regressions use isolated temporary directories with synthetic bytes and in-process HTTP requests. They verify public UI/health, mock account and metadata responses without persistent storage, and the raw private upload route remaining unavailable, without opening a socket or reading an existing upload folder.

```bash
cargo test --locked -p file_server route_tests
```

Further qualification requires a single real authentication/authorization implementation, verified session lifecycle, bound SQL parameters, a qualified persistent schema, safe path handling, and independent owner/shared/denied access regressions.
