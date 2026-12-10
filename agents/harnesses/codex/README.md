# codex harness image

Runs `codex-acp` (`@agentclientprotocol/codex-acp`, ACP over stdio, driving a `codex app-server`)
behind `harness-shim`, which serves it at `ws://<host>:7000/acp`. Image: `nasiko/harness-codex:<tag>`.

Versions are build args (`CODEX_VERSION, CODEX_ACP_VERSION`), pinned in the Dockerfile; override them with `--build-arg`.

The adapter's modes are patched at build (`patch-modes.mjs`, which fails the build when the adapter
no longer has the definitions it rewrites): Read-only, Workspace access and Auto review run Codex
without its own sandbox, which cannot start in a container, and with `untrusted` approvals, so Codex
asks before every patch and every command its rules do not allow; the session's sandbox is the
boundary and Nasiko's gate answers each request by the session's mode. Full access asks for nothing.
Nasiko never puts a session in Auto review, where Codex's own model would answer the requests; the
image starts the adapter in Workspace access (`INITIAL_AGENT_MODE`).

Codex 0.172 has no safe list under `untrusted`, so the image carries one as Codex exec-policy rules,
`/etc/codex/rules/read-only.rules` (Codex's system config layer, outside the session's `HOME`). These
run without asking in every mode: `ls`, `cat`, `head`, `tail`, `wc`, `pwd`, `nl`, `stat`, `which`,
`grep`, `git status`, `git rev-parse`, `git branch --list` / `--show-current`. A rule matches a
command's leading words and cannot exclude a later flag, so commands a flag makes run a program or
write ask instead: `find` (`-exec`, `-delete`), `rg` (`--pre`), `sed` (`-i`, `w`, `e`), `tree` (`-o`),
`file` (`-C`), `git diff`/`log`/`show` (`--output`, and the pager, diff and textconv programs a
repository's config names; Nasiko's gate keeps the repository's `.git` from the agent).

To refuse a request Codex offers only `cancel`, which also ends its turn.

The image also carries a model catalog (`/opt/codex/models.json`, named in `/etc/codex/config.toml`):
Codex's own bundled catalog plus a catch-all entry carrying Codex's own fallback values, so a model Codex does not know gets no
"Model metadata not found" warning at the start of every reply (`model-catalog.mjs`). It is built
from the release of `CODEX_VERSION`, with a digest per file, so it moves with `CODEX_VERSION`.
See [../README.md](../README.md) for the shim contract and build steps.
