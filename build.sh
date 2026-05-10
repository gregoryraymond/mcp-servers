#!/usr/bin/env bash
# Build all MCP servers and push to the in-cluster registry.
# Usage: ./build.sh           # build + push all
#        ./build.sh shell     # build + push just mcp-shell
#        ./build.sh fs        # build + push just mcp-filesystem
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REGISTRY="${REGISTRY:-localhost:30500}"

build_one() {
    local crate="$1"
    local image="${REGISTRY}/${crate}:latest"
    echo "=== Building ${image} ==="
    docker build -t "$image" -f "${SCRIPT_DIR}/${crate}/Dockerfile" "$SCRIPT_DIR"
    echo "=== Pushing ${image} ==="
    docker push "$image"
}

case "${1:-all}" in
    shell)  build_one mcp-shell ;;
    fs|filesystem)  build_one mcp-filesystem ;;
    all)
        build_one mcp-shell
        build_one mcp-filesystem
        ;;
    *)
        echo "usage: $0 [shell|fs|all]" >&2
        exit 2
        ;;
esac

echo "=== Done ==="
