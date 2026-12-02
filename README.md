# obelisknet-local

Obelisk cloud integrations for a local `obelisk server run`, so an app that uses them runs
unchanged on a laptop. Currently the `browser` integration.

## Browser

`obelisknet-local browser --app app.toml --server-config server.toml` reads the app's
`[cloud.integrations.<name>]` table with `type = "browser"` and serves the same session API as the cloud on `http://127.0.0.1:9195`. It is
the cloud's service from [obelisknet-lightpanda](https://github.com/obeli-sk/obelisknet-lightpanda)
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

Differences from the cloud:

- Lightpanda runs as your user, without the sandbox, egress proxy or firewall. Only request
  interception enforces `allowed_host`, and a normal session is not stopped from reaching loopback
  or private addresses by a page that bypasses interception.
- Session memory is checked by resident size instead of a cgroup limit, and sessions are not
  fitted into `cloud.memory`.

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

## Updating obelisknet-lightpanda

The crates are vendored from the `obelisknet-lightpanda` flake input, so one lock entry pins both
the crates and the Lightpanda binary:

```sh
nix flake update obelisknet-lightpanda
just vendor
```

## License

MIT, see [LICENSE](LICENSE). Lightpanda, which the browser integration starts as a separate
process, is AGPL-3.0.
