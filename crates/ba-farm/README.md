# Render workers

`ba` and `ba-daemon` in a standard build include the worker commands. A normal
session checks the existing host configuration's `farm` bit. Pairing and the
two internal broker modes own the network, not the editor or the MCP server.

## Pair two machines

1. On the worker run `ba worker join`. Send its printed **public ID** to the
   home operator. Leave the hidden input prompt open.
2. On home run `ba --session film worker host <public-id>`. Omit `--session`
   for the normal default. The grant shares that logical session's entire
   exact scene with that machine, including unused datablocks, packed media,
   texts and source path strings. Use separate sessions for separate trust
   groups.
3. Deliver the one-use `bakuwrk…` line through a trusted private channel. Paste
   it at the prompt and compare the displayed home ID. The ticket is bound to
   this worker's Ed25519 ID and expires in five minutes or on a home restart.
   A provisioner can pipe a single private line into `ba worker join -`;
   the worker ID goes to stderr. Keep the ticket out of command arguments,
   shell history, logs, task messages and environment variables.
4. Check `ba status` on home. `warming` includes the contained reference
   render. `idle` means a peer can pull a lease. A normal `render.sequence`
   or `render.contact_sheet` can now use that capacity. No shared filesystem
   or per-render worker selection is involved.
5. `ba worker revoke <public-id>` removes that machine's grants and fences
   its in-flight work. The invite ID also works before redemption. On a
   worker, revoke the home ID to remove the pairing and its local cache.
   Previously disclosed bytes cannot be recalled.

Repeat `host` for each allowed session. The session generation survives a park,
but once the document is destroyed a new session with the same name needs
another explicit grant. Already paired peers don't need another ticket.
`ba worker join` resumes the pinned home. On default persistent roots the
administrator also provisions a same-user login service; a private override
of the runtime/config/state tree stays private to that invocation. A stopped
broker preserves trust. The last revoke disables the role.

## What can run

The first cohort requires the same executable, Blender library, shim patch,
platform, colour profile and Cycles device class. CPU profiling includes the
model and instruction flags on Linux. Linux worker processes require a working
`/usr/bin/bwrap`, user namespaces and seccomp. The NVIDIA profile permits only
a single card, its control node and unified-memory node; a contained Cycles
reference render must actually pass. No device substitution occurs on retry.
The macOS and Windows render launchers currently report `no_sandbox`. Pairing
support does not certify Metal, App Sandbox, AppContainer or mixed-OS pixels.

The supported input is a self-contained, uncompressed exact copy (up to
512 MiB). The exporter checks live RNA, packed state, the native BPath walk
and reload identity. External assets, linked libraries, simulations, scene
actions, dirty image data or unsafe output nodes stay local. Pack external
assets before retrying. The supported output is 8-bit RGB/RGBA PNG, up to
64 MP and 256 MiB. Small previews, explicit per-cell camera overrides, shader
warmups, image-only sheets, stills, other engines and bakes keep the existing
local path. Missing eligible sheet cells retain their order and duplicates.

Host render settings and output names never become remote commands. The
numeric recipe, exact scene and image receipts travel on `baku/render/1`.
After authorization the worker requests only the missing leaves of one
manifest, verified by SHA-256 and BLAKE3. The local `iroh-blobs` store has
no network protocol or public blob tickets. There is one independently
admitted render child per worker. Foreground requests, queue priority and
residency pressure take precedence. The home actor also takes leases, verifies
every result and owns final publication, labels, image statistics and MP4/audio.
Failed or lost attempts can be recomputed; only the first verified receipt
for an ordinal counts. A broker or actor crash ends live run authority; retry
the public render. A hash proves byte identity, not that an untrusted operator
rendered honest pixels.

## Local settings and inspection

Direct addresses are the default. Optional `farm-policy.json` in Baku's
configuration directory is read by the broker on activation. For example:

```json
{"relay":true,"mdns":false,"device":"CPU"}
```

`relay` permits the built-in iroh relay origins and a 256 MiB per-run home
budget including results. Enable it on both sides for relay fallback. `mdns`
opts in to local-IP discovery, never trust. `device` can pin a local profile;
when absent the broker considers the normal GPU policy and supported devices.
`loopback:true` is an isolated test mode, incompatible with relay and mDNS.

`workers.json` holds public identities, grants, revocations and invite digests.
Private key storage uses a separate owner-only file on Linux, Keychain on macOS,
or user-scope DPAPI on Windows. The CAS and journals live under the local state
directory's `farm` folder. The bounded status snapshot is stale after 10 s.
`ba status` can display just the farm with tasks disabled. MCP status reports
ID prefixes; there are no worker MCP tools.
