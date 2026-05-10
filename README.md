# mcp-servers

Rust MCP servers built on [`rmcp`](https://crates.io/crates/rmcp), exposing
Streamable HTTP endpoints that Open WebUI 0.8+ can consume natively as
`type: mcp` tool servers (no mcpo bridge).

## Crates

| Crate            | Tools                                                          | Default port |
|------------------|----------------------------------------------------------------|--------------|
| `mcp-shell`      | `run_command`                                                  | 8000         |
| `mcp-filesystem` | `list_directory`, `list_directory_with_sizes`, `read_file`, `get_file_info`, `search_files`, `list_allowed_directories` | 8000 |

Both servers expose two HTTP endpoints:

- `GET /healthz` → `200 ok`
- `* /mcp/*`     → MCP Streamable HTTP

## Build

Both images push to a local registry (default `localhost:30500`):

```bash
./build.sh        # build + push both
./build.sh shell  # only mcp-shell
./build.sh fs     # only mcp-filesystem
REGISTRY=ghcr.io/me ./build.sh    # different registry
```

Local Rust development:

```bash
cargo build --release
target/release/mcp-shell                 # binds 0.0.0.0:8000
target/release/mcp-filesystem /tmp /var  # allowed roots as positional args
```

## Wiring into Open WebUI

Admin Panel → Settings → Tools → "+" →

- Type: **MCP**
- URL:  `http://<service>.<namespace>.svc.cluster.local:8000/mcp`

## Deployment notes (Kubernetes)

- Both binaries run as uid 1000, no root caps required.
- `readOnlyRootFilesystem: true` works; mount `/tmp` as `emptyDir` for
  shell scratch space.
- For `mcp-filesystem`, mount your directory under `/data` as
  `readOnly: true` and the kernel guarantees no writes regardless of
  what tools the model attempts to call.
- For `mcp-shell`, mount a PVC at `/workspace` for persistent state
  across pod restarts.
