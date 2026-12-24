---
name: project
description: "etv-station: how to verify it works (the daemon booted locally against examples/, the web dashboard, channel review), where its logs live (dev runs under tmp/, the prod container's stdout and data/diag/) and how to fetch them, and how swarm workers build it. Read before declaring a change verified, before diagnosing anything that happened while it ran, and before the first build in a swarm worktree."
---

# etv-station

- **Verify** — read [verify.md](verify.md) before reporting any change works.
- **Logs** — read [logs.md](logs.md) when something happened while it ran: in a dev run or in
  the prod container, at a time. It fetches the lines itself; never ask the user to paste them.
- **Swarm** — read [swarm.md](swarm.md) before the first build or test in a swarm worktree.

- **UI words** — in this repo a request about the "dashboard", a "channel view" or the "channel selector" means the web dashboard, `crates/etv-station/src/web_ui/shell.html` (the lineup rail, the phone's channel sheet, the Channels views). Another app's page, an IPTV player included, is that app's own request: ask before touching it.

- **Pools is where a pool is configured** — Channels › Pools is a list of the channel's pools beside one pool shown at a time, and the person uses it to change that pool (profile keywords and genres, sources, config), not only to read it. A change to this page is judged by whether it makes editing one pool easier; a long page of every pool open at once is the wrong shape.

The scripts these sections call live in `tools/`.
