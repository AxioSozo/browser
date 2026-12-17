# AxioSozo browser foundation

Main runs the native macOS shell. Keep Zen as an isolated rollback path.
No Electron, external Chromium window, or iframe may count as dual-engine integration.
Never claim READY unless real macOS E1/E2 pass. Preserve TLS, sandboxing, permissions,
profiles, accessibility, extensions, and development tools. No live provider calls
without separate explicit authorization. Never read personal profile data or credentials.

Use ./dev setup and ./dev test through the project storage wrapper.
Keep caches and test profiles separate from existing builds and user data.
Never remove other builds, move profiles or install over an existing browser.

Workstreams are explicitly authorized: Zen, CEF, providers, and integration/security.
Each owns separate paths; integration lead alone owns root dev, shared contracts,
lockfile, and final status. Do not modify another workstream's paths without coordination.
All claimed evidence must come from actual commands, fixtures, and screenshots.
Never install provider clients, open login UI, start MCP, or execute upstream lifecycle
hooks merely for discovery. Review scripts before execution. No pushes/releases.
