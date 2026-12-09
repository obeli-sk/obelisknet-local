# obelisknet-local

Obelisk cloud integrations for a local `obelisk server run`, so an app that uses them runs
unchanged on a laptop: the `browser` and `sql` integrations.

## Browser

`obelisknet-local browser --app app.toml --server-config server.toml` reads the app's
`[cloud.integrations.<name>]` table with `type = "browser"` and serves the same session API as the cloud on `http://127.0.0.1:9195`. It is
the cloud's service from [obelisknet-integrations](https://github.com/obeli-sk/obelisknet-integrations)
with the same Lightpanda release, so steps, request interception, session logs and denial system
events behave the same. Both files are re-read when they change; a change ends open sessions, as
the cloud's restart does.

Point the local server at it:

```sh
export BROWSER_URL=http://127.0.0.1:9195
export OBELISK_API_TOKEN=...   # Same for both, so denials show up as system events.
```

```toml
# server.toml
[integrations]
origins = ["http://127.0.0.1:9195"]

# Only for debug sessions: the cloud's loopback `debug` server.
[http_server.debug]
listening_addr = "127.0.0.1:9092"
```

Debug entries name the debug server through a `public_env` variable, never its address, which in
the cloud is a host detail:

```toml
# app.toml
public_http_servers = ["debug"]

[[cloud.integrations.browser.allowed_host]]
url_prefix = "${DEBUG_BASE_URL}/"
methods = ["GET"]

[public_env]
DEBUG_BASE_URL = { type = "internal", source = "http-server-url", http_server = "debug" }
```

The Nix package and dev shell supply Lightpanda for x86_64 and aarch64 Linux and aarch64 macOS.
Each session's Lightpanda starts with a clean environment in a sandbox:

- On Linux, rootless Bubblewrap, which requires unprivileged user namespaces. The sandbox has
  no network and exposes only the runtime dependencies, CA bundle and the session's sockets. The
  Nix package and dev shell supply Bubblewrap and the browser runtime closure.
- On macOS, Seatbelt through the system's `sandbox-exec`. The browser can connect only to its
  session's proxy port on loopback and serve its CDP socket, writes only to the session's
  directory and cannot read the user's home directory. The proxy port is not authenticated, so
  other local processes could also send requests through it, under the same rules.

Where neither sandbox can run, pass `--unsandboxed` or set `OBELISKNET_BROWSER_UNSANDBOXED=true`.
Lightpanda then runs directly, still with a clean environment and its session's proxy on a loopback
port. Lightpanda has no sandbox of its own, so a compromised browser could connect around the
proxy, ignoring `allowed_host`, and read anything your user can. Ubuntu 24.04 and later restrict
unprivileged user namespaces with AppArmor. Instead of running unsandboxed there, allow them for
Bubblewrap with a profile like the one in `.github/workflows/ci.yml`.

Each session reaches the network through its own proxy. Normal sessions can reach allowed
public destinations. Debug sessions can reach only the configured `127.0.0.1` debug listener,
and the proxy checks its allowed methods and paths. CDP interception checks HTTPS methods and
paths inside Lightpanda, since the proxy forwards TLS without decrypting it.

The local memory limit checks Lightpanda's resident size. The cloud uses cgroups and fits
session memory into `cloud.memory`.

## SQL

`obelisknet-local sql --app app.toml` serves the app's `[cloud.integrations.<name>]` table with
`type = "sql"` on `http://127.0.0.1:9198`: Hrana over HTTP with JSON (v2 `POST /v2/pipeline` and
v3 `POST /v3/pipeline` and `/v3/cursor`), the protocol of libSQL clients, from a SQLite file. It is the cloud's service from
[obelisknet-integrations](https://github.com/obeli-sk/obelisknet-integrations), including the Studio at
`http://127.0.0.1:9198/studio/`. Batons are refused, so transactions are `batch` requests.

The file defaults to `apps/<app_name>/sql/app.sqlite` in Obelisk's data directory
(`~/.local/share/obelisk` on Linux), where `obelisk cloud app db pull --sql` restores the cloud's
database; `--db` picks another. The migrations named by `migrations = { dir = "..." }` are applied
at start and whenever app.toml or a migration file changes. An edited migration that was already
applied is an error: delete the local file to start over.

```sh
export DATABASE_URL=http://127.0.0.1:9198
```

## Example

`example/` is an app whose activity reads page titles: its own page through a debug session and
`https://example.com` through a normal one.

```sh
nix develop
just browser   # One terminal.
just serve     # Another.
curl 'http://127.0.0.1:9090/read?url=https://example.com/&debug=false'
just e2e       # Both, with checks.
```

## Updating the vendored crates

The crates are vendored from the `obelisknet-integrations` flake input, so one lock entry pins
the crates and the Lightpanda binary:

```sh
nix flake update obelisknet-integrations
just vendor
```

`scripts/update-integrations.sh SOURCE` vendors from a checkout instead.

## License

MIT, see [LICENSE](LICENSE). Lightpanda, which the browser integration starts as a separate
process, is AGPL-3.0.
