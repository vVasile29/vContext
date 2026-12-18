# Tipfela deployment notes

Snapshot of [vVasile29/vContext](https://github.com/vVasile29/vContext) taken from the
working tree on VM 101 (`/home/debian/docker-tipfela/context/source`) on 2026-12-18 —
vendored without upstream git history, so this repo starts fresh from this tree.

Tipfela-specific additions (the `-mcp1` build deployed at context.tipfela.de):

- `vctx-mcp` crate and the MCP endpoint wiring in `vctx-server` — exposes the
  Model Context Protocol surface used by agents (`/mcp`).

Build and deploy live in the `tipfela/infra` repo under `context/`
(`build-vm.sh` compiles this source in a Rust container and ships `context/bin/vcontext`).
