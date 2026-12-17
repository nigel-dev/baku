<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/baku-dark.svg">
    <img alt="Baku" src="assets/logo/baku-light.svg" width="440">
  </picture>
</p>

Agents write [Psychoscript](https://github.com/anomalyco/psychoscript). Blender does the rest.

No add-on, no arbitrary Python: agents get a confined language, exact rollback and snapshots in a headless Blender that stays warm.

Runs on Linux x86_64, macOS Apple silicon, and Windows x64.

[Read-only session RPC](SESSION-WATCH.md): discover sessions, stream evaluated scene changes, and request previews locally or over paired iroh connections.

## Install

```sh
curl -fsSL https://anoma.ly/release/baku/cli/stable/install | sh
```

Windows x64 (PowerShell):

```powershell
irm https://anoma.ly/release/baku/cli/stable/install-ps1 | iex
```

In a sandbox where `~/.baku` isn't writable, run `ba` with `BAKU_RUNTIME_DIR=/tmp/baku`.

## Set up your agent

Paste this to your agent:

```text
Set up Baku, a headless Blender for agents
(https://github.com/anomalyco/baku):
1. Install it:
   Linux/macOS: curl -fsSL https://anoma.ly/release/baku/cli/stable/install | sh
   Windows (PowerShell): irm https://anoma.ly/release/baku/cli/stable/install-ps1 | iex
2. Add the skill: copy ~/.local/share/baku/current/skills/baku (Windows:
   %LOCALAPPDATA%\baku\current\skills\baku) into your
   skills folder. Check that "baku" is listed. If it's missing, refresh
   the skill list or ask the user to do so.
3. Connect it: use the ba CLI, or add the MCP server "baku" with
   the command: ba mcp --session film7-shot04
   Replace film7-shot04 with a unique name. Without --session or
   BAKU_SESSION, legacy clients share "default".
   For OpenCode, use this global mcp.servers.baku entry to share one
   process across folders, with independent Blender sessions:
   {"type":"local","command":["ba","mcp"],"cwd":"~","pool":true}
   Stateless MCP has no default session: create one with
   session_open({session:"film7-shot04",path}) or session_reset({}).
   A supplied name creates or replaces its scene. Omit it for a new id.
   An anonymous foreground reset expires after 10 minutes unused.
   Pass the id to Blender tools. Reconnect with session_list({}), never
   by reopening. Use absolute paths. Set a unique request_key on the
   original open/reset and reuse it on retries within 24 hours.
   For direct tools, --no-output-schema reduces catalog size; keep
   output schemas for code mode. schema_search and schema_describe
   take an optional session
   (any live one answers). ba session.list is the same local view from
   the CLI, for this runtime root. Save before a session ends, and
   close only your own with session_shutdown({session}).
4. Check it: ba --session setup session.ping,
   then ba --session setup session.shutdown
5. Learn it from the tool: ba guide, ba --help, ba describe <command>. Over MCP, use `ba_describe {topic}` for one guide section, e.g. `{"topic":"bpy to JS"}`.
```

## Editing and rendering

Each document has its own CPU-only Blender process. Opening, scripting,
saving and restoring scenes never reserve GPU capacity. You can keep editing
other documents while the card is busy. A job still owns its own session
until it finishes. Use `job.wait` or `job.cancel` with that session.

EEVEE, Workbench, GPU Cycles and GPU image bakes use isolated render workers.
The first GPU call starts one; the next can reuse its loaded scene, shaders
and persistent render data. `render.frame`, `render.sequence` and
`render.contact_sheet` use the same parameters as before. A Cycles CPU
render runs in the editor. `device: "CPU"` always bypasses GPU admission.
`bake.physics` and `bake.clear` modify the live scene and stay local.

`session.info.pid` identifies the editor. `gpu.enabled` reports whether
GPU rendering is allowed, not ownership of a GPU context. `gpu.worker_pid`
is null until a renderer is running. `gpu.vram_mib` is the renderer's
latest measured usage where the driver supports it. `session.ping` with
`init_gpu: true` explicitly warms the renderer. A failed renderer leaves
the editor and its undo history alive. Retry a failed render explicitly.

Two host policies are independent: `gpu_slots` (default 2 concurrent GPU
renders) and `max_gpu_sessions` (default 3 warm GPU processes). When a new
renderer needs capacity, the least recently used idle replica exits. The
author keeps the scene, snapshots, job history and preview files. Only
GPU work waits for a renderer. Under VRAM pressure an idle renderer can
also release render data without unloading its scene. A renderer is idle
between GPU calls even if its author is still computing inside a script.

`config.set` never starts a renderer. AUTO and CPU work without one.
To apply or persist a named GPU backend, warm the renderer first with
`session.ping` and `init_gpu: true`. `apply_engine: false` can store an
unverified backend only as a session preference.

Worker heartbeats cover slot waits and long frames, not just changes in
progress. They signal a live connection, not a healthy Blender render.
A stuck background render can keep its slot until you use `job.cancel`.
Local `render.frame` has no runtime limit. Opt-in `render.frame --farm remote`
uses the [farm's per-unit limits](crates/ba-farm/README.md). `script.run` enforces its own work
budget, excluding GPU admission waits.

Live simulation caches cannot travel with an isolated render. GPU work
is refused for unbaked cloth, soft bodies, particles, dynamic paint and
rigid bodies, and for simulation zones whose bake cannot be verified.
Use a portable bake where supported, or Cycles CPU in the author.

`gpu.cycles_device` can be `AUTO` until the first GPU request.
`elapsed_ms` includes worker startup, residency admission and scene transfer.
`gpu_wait_ms` covers the GPU slot and VRAM wait. `first_render_in_session`
is per engine and rendering process. The daemon log identifies exact vs
patched scene transfers and their timings.

Inside scripts use `await ba.render.frame(...)` or `await ba.render.sequence(...)`.
Raw `render.render` and `render.opengl` are refused in GPU-enabled sessions.
Isolated bakes return internal image pixels. Vertex colours, external
destinations and dirty tiled images cannot be transferred and are refused.
The renderer checks size and modification time for external inputs,
including image sequences, movie files, UDIM tiles, volumes and disk
caches. Reload or reopen files that change on disk. Inputs that cannot
be verified prevent rendering, not editing. Mesh Edit Mode is flushed
without leaving it. Exit sculpt or paint mode before rendering.

### Review an edit in one call

With a file open, put the edit in `script_run` and its outputs in `post`:

```json
{
  "root": "//",
  "code": "D.objects.get('Hero').location=[1,0,0]",
  "post": {
    "save": "//take01.blend",
    "preview": {"reference": "//target.png"},
    "log": {"path": "takes.jsonl", "entry": {"round": 1, "rationale": "shift right"}}
  }
}
```

`//` means beside the open file. After commit, this writes a fresh copy,
renders `take01.png`, and appends the absolute paths to the optional log.
Use a new name each round on a filesystem with hard links. Parent folders
can be symlinks; outputs must be new and the log must stay under `root`.
On `post.error` earlier steps stand; retry only the missing work. These
copies, rendered images and append-only log entries are published after
commit, outside the file journal. Restoring a snapshot leaves them intact.

Inspect the new view and `post.preview.reference.guide`. The saved frame
stays full size. Set `preview.attach` to `full` for the comparison image,
or use `attach: "none"` on intermediate `ba.render.frame` calls. The
reference must be a different file from the output. Use literal frame
numbers instead of `#` in JPEG and EXR still paths. Trial paths stay in
`previews`; a warning lists up to five skipped paths and counts any others.
`detail: true` requests all views within the reply limit. The next posted
review replaces the previous scratch preview, not its saved image.

### Reusing compiled shaders

Sessions share `<runtime>/shader-cache`. If each task gets a new runtime,
set `BAKU_CACHE_DIR` (or `cache_dir` in the host config) **before startup**
to the same private, writable local directory. Mount just that directory
read/write in each trusted sandbox; keep session directories separate.
For example, with a read-only root in bubblewrap:

```sh
cache="$PWD/.cache/baku-shaders"
mkdir -p -m 700 "$cache"
# Add to the sandbox arguments, after any mounts that hide the parent:
# --tmpfs /tmp --bind "$cache" /tmp/shaders --setenv BAKU_CACHE_DIR /tmp/shaders
```

This root overrides inherited `XDG_CACHE_HOME`, `OPTIX_CACHE_PATH`,
`CUDA_CACHE_PATH`, `__GL_SHADER_DISK_CACHE_PATH` and `MESA_SHADER_CACHE_DIR`
inside Baku. Keep driver databases on local storage. Use separate roots
for different Blender builds to avoid evicting each other's kernels.
Cycles also uses the root for eligible Metal archives on macOS 15.4+. Native Windows Blender
caches under `%LOCALAPPDATA%` follow platform policy.

`BAKU_SHADER_CACHE_SIZE` budgets half for the graphics driver, one eighth
each for OptiX and CUDA, and the rest for Blender SPIR-V. Baku trims only
its SPIR-V share. Drivers manage their own databases; explicit kernel
limits and independent archives can change total usage. Zero disables
persistent caching. If a bucket or trim lock fails, `session.info` reports
`gpu.cache_fallback` with the reason and scratch root. Renderer restarts
can reuse that cache until the session closes. If even the scratch
cache is unavailable, editing continues with disk caching disabled.

### Sharing idle render capacity

Standard builds include [render workers](crates/ba-farm/README.md). To opt
in, run `ba worker join` on the render machine, then
`ba --session film worker host <worker-id>` at home. Paste the short-lived
ticket into the worker's hidden prompt. A grant shares the **whole scene**
with that machine. `ba status` shows available lanes, and
`ba worker revoke <worker-id>` removes access.

Workers with verified containment pull independent Cycles sequence frames
and missing contact-sheet tiles. For OptiX and Metal together, enable
`mixed` previews on both machines. Home compares a shared frame before
assigning work to a different GPU profile and keeps the job and final files.
See the [Linux–Mac validation](CROSS-OS-VALIDATION.md). Unconfigured
installations start no farm services.

### Idle checkpoints

At idle timeout a GPU-enabled session parks an eligible scene and exits.
`ba-daemon --park-on-idle` opts a CPU-only session into this behavior.
Other idle sessions shut down. `idle_shutdown_secs: 0` disables the timer.
Save first: unparkable unsaved changes will be lost.

`ba session.list` shows parked documents and quarantined manifests. Listing,
closing and reading completed jobs do not wake a scene. Continue by id; an
explicit open/reset replaces the scene. A CPU-only wake of a GPU-enabled
document reports `_recovery.warning`. A CPU-only document stays GPU-free.

Checkpoints live in `<runtime>/sessions/logical/<id>/`. Waking releases
the space. At the next park, expired checkpoints including unsaved edits
are collected first (`parked_ttl_secs`, default 86400; 0 disables expiry).
The `max_parked_bytes` limit (default 4294967296) evicts replaceable copies
oldest first and protects unexpired unsaved changes. An expired name reports
the eviction reason; explicitly open/reset it to start over.
