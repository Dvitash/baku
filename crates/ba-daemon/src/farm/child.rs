//! Restricted render-child bootstrap for one sealed farm unit.
//!
//! This file is the only code a contained child runs: it reads one typed
//! [`Task`] frame from the inherited pipe, proves that the process is already
//! inside the broker's bubblewrap boundary, opens the fixed sealed scene, and
//! calls the farm render primitive directly. It never dispatches a Baku
//! command, builds a request, reads a path/settings/parameter from the wire, or
//! starts another process. The parent owns admission, transfer and cancellation
//! (a process-group kill reaches every thread here).
//!
//! The child writes exactly one fixed output, `/out/frame.png`. Blender scratch
//! is confined to a private directory created on the private `/jobs` tmpfs and removed when
//! the child ends. Any failed proof, malformed task, unsupported scene, wrong
//! backend or oversized frame is an error: the child leaves no committed frame
//! behind and exits non-zero.

use anyhow::{Context, Result, anyhow, bail};
use ba_commands::blend_digest;
use ba_commands::handlers::render::{
    activate_cycles_device, enabled_cycles_devices, render_farm_unit,
};
use ba_commands::render_export::eligible;
use ba_commands::shots::MAX_FRAME;
use ba_protocol::farm::{Device, Recipe, Unit};
use blender_sys::BlenderEngine;
use serde::{Deserialize, Serialize};

/// The only task shape the child accepts. Unknown fields are refused so a
/// newer parent cannot smuggle a second command, extra paths or settings in.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Task {
    pub recipe: Recipe,
    pub unit: Unit,
    /// Only the local launcher constructs the fixed factory-scene probe.
    #[serde(default)]
    pub probe: bool,
}

impl Task {
    pub fn probe(device: Device) -> Self {
        Self {
            recipe: Recipe {
                product: ba_protocol::farm::Product::Sequence,
                device,
                width: 64,
                height: 64,
                percentage: 100,
                samples: 1,
            },
            unit: Unit {
                ordinal: 0,
                frame: 1,
                recipe_index: 0,
            },
            probe: true,
        }
    }
}

/// Largest task frame accepted from the typed pipe (2 KiB).
const TASK_BYTES: usize = 2 * 1024;
/// The sealed scene is always opened from here, never from a wire value.
const INPUT: &str = "/in/scene.blend";
/// The only output directory the child may write.
const OUTPUT_DIR: &str = "/out";
/// The only committed output file.
#[cfg(target_os = "linux")]
const OUTPUT: &str = "/out/frame.png";
/// The worker's input-bundle cap, checked before any allocation.
#[cfg(target_os = "linux")]
const MAX_INPUT_BYTES: u64 = ba_farm::MAX_SCENE as u64;
/// The worker's returned-image cap (256 MiB), checked before writing.
const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;
/// A run cannot hold more units than Blender's frame range has positions.
const MAX_ORDINAL: u32 = (MAX_FRAME as u32) * 2;
/// A recipe table index is bounded to a small u16-sized table in v1.
const MAX_RECIPE_INDEX: u32 = 0;

/// Read one task and render it. The process is disposable: success means the
/// frame was committed at [`OUTPUT`]; every other outcome is an error.
pub(super) fn serve() -> Result<()> {
    // Containment is proved before Blender, its plugins, drivers or any file
    // from the bundle can run. The child never relaxes this if a proof fails.
    platform::prove()?;

    let mut stdin = std::io::stdin().lock();
    let task: Task = ba_protocol::read_frame_with_limit(&mut stdin, TASK_BYTES)
        .context("render child could not read its task frame")?
        .ok_or_else(|| anyhow!("render child received no task"))?;
    let dimensions = validate_task(&task)?;
    if task.recipe.device == Device::Cpu {
        #[cfg(target_os = "linux")]
        {
            let limit = libc::rlimit {
                rlim_cur: 16 << 30,
                rlim_max: 16 << 30,
            };
            // SAFETY: the trusted bootstrap only lowers its own address-space limit.
            if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
                bail!("cannot bound render memory");
            }
        }
    }

    let expected_digest = if task.probe {
        let reference = Task::probe(task.recipe.device);
        if task.recipe != reference.recipe || task.unit != reference.unit {
            bail!("invalid reference probe");
        }
        None
    } else {
        Some(input_digest()?)
    };

    let prepared = platform::prepare_outputs()?;
    let gpu = !matches!(task.recipe.device, Device::Cpu);
    let engine = BlenderEngine::init_default(gpu).context("cannot initialise Blender")?;

    // Baku always compiles auto-run off, but verify what this library reports
    // before opening a file: a mismatched build must not run scene scripts.
    require_autorun_disabled()?;

    if let Some(digest) = expected_digest {
        engine
            .file_open_copy(INPUT)
            .context("cannot open the sealed scene")?;
        eligible(&engine)
            .map_err(|why| anyhow!("scene is not eligible for remote rendering: {why}"))?;
        verify_reload(&engine, digest)?;
    } else {
        // The bundled factory document has a camera and geometry. No peer
        // data is opened on this branch and both RNA keys are fixed.
        engine.rna_set_str("scene.render.engine", "CYCLES")?;
        engine.rna_set_str("scene.cycles.device", if gpu { "GPU" } else { "CPU" })?;
    }
    ensure_backend(&engine, task.recipe)?;

    let frame = render_farm_unit(&engine, task.recipe, task.unit, prepared.scratch())
        .map_err(|e| anyhow!("farm render failed: {e}"))?;
    if gpu && !matches!(blender_sys::cycles_kernels_state(), "none" | "ready") {
        bail!("Cycles kernels not ready");
    }
    drop(engine);

    validate_frame(&frame, dimensions)?;
    platform::write_frame(&frame)
}

fn validate_task(task: &Task) -> Result<[u32; 2]> {
    let dimensions = task.recipe.dimensions().ok_or_else(|| {
        anyhow!(
            "recipe is outside the farm budget: {}x{} at {}% and {} samples",
            task.recipe.width,
            task.recipe.height,
            task.recipe.percentage,
            task.recipe.samples
        )
    })?;
    if !(-MAX_FRAME..=MAX_FRAME).contains(&task.unit.frame) {
        bail!("unit frame {} is outside Blender's range", task.unit.frame);
    }
    if task.unit.ordinal > MAX_ORDINAL {
        bail!(
            "unit ordinal {} is outside the run bound",
            task.unit.ordinal
        );
    }
    if task.unit.recipe_index > MAX_RECIPE_INDEX {
        bail!(
            "recipe index {} is outside the bound",
            task.unit.recipe_index
        );
    }
    Ok(dimensions)
}

fn input_digest() -> Result<u64> {
    let bytes = std::fs::read(INPUT)?;
    Ok(blend_digest::digest_blend(&bytes, &[])
        .map_err(anyhow::Error::msg)?
        .global)
}

fn verify_reload(engine: &BlenderEngine, expected: u64) -> Result<()> {
    let saved = engine
        .file_save_exact_bytes(INPUT)
        .with_context(|| format!("cannot re-save the reopened scene as {INPUT}"))?;
    let digest = blend_digest::digest_blend(&saved, &[]).map_err(|why| {
        anyhow!("cannot digest the reopened scene although the sealed input was readable: {why}")
    })?;
    if digest.global != expected {
        bail!("reopened scene digest differs from the sealed input");
    }
    Ok(())
}

fn require_autorun_disabled() -> Result<()> {
    let raw = blender_sys::app::values_json().context("cannot read bpy.app values")?;
    let values: serde_json::Value =
        serde_json::from_str(&raw).context("bpy.app values are not JSON")?;
    match values.get("autoexec") {
        Some(serde_json::Value::Bool(false)) => {}
        _ => bail!("Blender reports script auto-run enabled"),
    }
    if matches!(
        values.get("autoexec_override"),
        Some(serde_json::Value::Bool(true))
    ) {
        bail!("Blender reports a script auto-run override");
    }
    Ok(())
}

/// Make the requested compute backend exact. A CPU recipe runs in a GPU-free
/// process; a GPU recipe must have brought the backend up and switched on at
/// least one device of exactly the requested kind.
fn ensure_backend(engine: &BlenderEngine, recipe: Recipe) -> Result<()> {
    let requested = recipe.device.backend();
    if matches!(recipe.device, Device::Cpu) {
        if engine.gpu_enabled() {
            bail!("a CPU recipe cannot run in a GPU-initialised child");
        }
        let (chosen, _) =
            activate_cycles_device(engine, "CPU").context("cannot pin Cycles to the CPU")?;
        if chosen != "CPU" {
            bail!("Cycles chose {chosen} for a CPU recipe");
        }
        return Ok(());
    }

    if !engine.gpu_enabled() {
        bail!("a {requested} recipe needs a GPU, but the child came up GPU-free");
    }
    let (chosen, _) = activate_cycles_device(engine, requested)
        .with_context(|| format!("cannot activate the {requested} compute backend"))?;
    if chosen != requested {
        bail!("Cycles chose {chosen} for a {requested} recipe");
    }
    let state = enabled_cycles_devices().context("cannot read the Cycles devices")?;
    if state.get("compute_device_type").and_then(|v| v.as_str()) != Some(requested) {
        bail!("Cycles compute device is not {requested}: {state}");
    }
    if state
        .get("devices")
        .and_then(|v| v.as_array())
        .is_none_or(|devices| devices.is_empty())
    {
        bail!("Cycles has no enabled {requested} device");
    }
    if let Some(choice) = scene_cycles_device(engine) {
        let expected = "GPU";
        if choice != expected {
            bail!("scene.cycles.device is {choice}, but the recipe is {requested}");
        }
    }
    Ok(())
}

/// The scene's own Cycles device switch, when the property exists.
fn scene_cycles_device(engine: &BlenderEngine) -> Option<String> {
    engine
        .rna_get_json("scene.cycles.device")
        .ok()
        .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
}

fn validate_frame(frame: &[u8], dimensions: [u32; 2]) -> Result<()> {
    if frame.is_empty() {
        bail!("render produced an empty frame");
    }
    if frame.len() > MAX_FRAME_BYTES {
        bail!(
            "render produced {} bytes, over the {MAX_FRAME_BYTES} byte frame cap",
            frame.len()
        );
    }
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    if frame.get(..8) != Some(PNG_SIGNATURE.as_slice())
        || frame.get(12..16) != Some(b"IHDR".as_slice())
        || frame.len() < 24
    {
        bail!("render did not return a PNG frame");
    }
    let chunk_length = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]);
    if chunk_length != 13 {
        bail!("PNG IHDR chunk has length {chunk_length}, expected 13");
    }
    let width = u32::from_be_bytes([frame[16], frame[17], frame[18], frame[19]]);
    let height = u32::from_be_bytes([frame[20], frame[21], frame[22], frame[23]]);
    if [width, height] != dimensions {
        bail!(
            "render produced {width}x{height}, expected {}x{}",
            dimensions[0],
            dimensions[1]
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{INPUT, MAX_INPUT_BYTES, OUTPUT, OUTPUT_DIR};
    use anyhow::{Context, Result, anyhow, bail};
    use std::fs::{self, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    /// A private scratch directory inside `/out`, removed on every exit path.
    pub(super) struct Prepared {
        scratch: PathBuf,
    }

    impl Prepared {
        pub(super) fn scratch(&self) -> &Path {
            &self.scratch
        }
    }

    impl Drop for Prepared {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.scratch);
        }
    }

    /// Prove that this process is already inside the broker's Linux containment.
    ///
    /// The checks are deliberately about the running process, not about an
    /// environment variable or a wire claim: a private PID namespace with this
    /// process as init, no-new-privs, only loopback networking, a typed stdin
    /// pipe and no inherited sockets, no Baku/user environment, a regular
    /// non-symlinked sealed scene on a read-only mount, a writable `/out`, and
    /// no visible home directories. Anything unprovable is a hard error.
    pub(super) fn prove() -> Result<()> {
        require_bwrap_init()?;
        require_no_new_privs()?;
        require_no_network()?;
        require_pipe_and_no_sockets()?;
        require_scrubbed_environment()?;
        require_paths()?;
        require_mounts()?;
        require_no_user_dirs()?;
        // stdout carried the trusted launcher's one-shot PID report; don't
        // send the renderer's own diagnostic output into that closed pipe.
        use std::os::fd::AsRawFd;
        let sink = OpenOptions::new().write(true).open("/dev/null")?;
        // SAFETY: sink is a live descriptor and the child is single threaded.
        if unsafe { libc::dup2(sink.as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn status_field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':').map(str::trim))
    }

    /// Require bubblewrap's PID-1 reaper, which owns process-tree teardown.
    fn require_bwrap_init() -> Result<()> {
        let comm = fs::read_to_string("/proc/1/comm").context("cannot read /proc/1/comm")?;
        if !comm.trim().starts_with("bwrap") {
            bail!("PID 1 is {:?}, not bubblewrap's init", comm.trim());
        }
        Ok(())
    }

    fn require_no_new_privs() -> Result<()> {
        let status =
            fs::read_to_string("/proc/self/status").context("cannot read /proc/self/status")?;
        if status_field(&status, "Seccomp") != Some("2")
            || status_field(&status, "CapEff") != Some("0000000000000000")
        {
            bail!("missing syscall filter or ambient capabilities");
        }
        match status_field(&status, "NoNewPrivs") {
            Some("1") => Ok(()),
            other => bail!("NoNewPrivs is {other:?}, not 1"),
        }
    }

    fn require_no_network() -> Result<()> {
        let devices = fs::read_to_string("/proc/net/dev").context("cannot read /proc/net/dev")?;
        let mut interfaces = Vec::new();
        for line in devices.lines().skip(2) {
            if let Some((name, _)) = line.split_once(':') {
                interfaces.push(name.trim().to_string());
            }
        }
        if interfaces.len() != 1 || interfaces[0] != "lo" {
            bail!("private network namespace still has interfaces {interfaces:?}");
        }

        let routes =
            fs::read_to_string("/proc/net/route").context("cannot read /proc/net/route")?;
        for line in routes.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if let Some(interface) = fields.first()
                && *interface != "lo"
            {
                bail!("IPv4 route leaves the private network through {interface}");
            }
        }
        let routes6 = fs::read_to_string("/proc/net/ipv6_route")
            .context("cannot read /proc/net/ipv6_route")?;
        for line in routes6.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if let Some(interface) = fields.last()
                && *interface != "lo"
            {
                bail!("IPv6 route leaves the private network through {interface}");
            }
        }
        Ok(())
    }

    fn require_pipe_and_no_sockets() -> Result<()> {
        let stdin = fs::read_link("/proc/self/fd/0").context("cannot inspect stdin")?;
        if !stdin.to_string_lossy().starts_with("pipe:[") {
            bail!("stdin is not the typed task pipe: {}", stdin.display());
        }
        for entry in fs::read_dir("/proc/self/fd").context("cannot list inherited descriptors")? {
            let entry = entry.context("cannot read an inherited descriptor entry")?;
            let Ok(descriptor) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            if descriptor <= 2 {
                continue;
            }
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if target.to_string_lossy().starts_with("socket:[") {
                bail!(
                    "child inherited a socket at descriptor {descriptor}: {}",
                    target.display()
                );
            }
        }
        Ok(())
    }

    fn require_scrubbed_environment() -> Result<()> {
        const FORBIDDEN: &[&str] = &[
            "DBUS_SESSION_BUS_ADDRESS",
            "DISPLAY",
            "LD_AUDIT",
            "LD_PRELOAD",
            "PYTHONHOME",
            "PYTHONPATH",
            "SSH_AUTH_SOCK",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
        ];
        for name in FORBIDDEN {
            if std::env::var_os(name).is_some() {
                bail!("environment still carries {name}");
            }
        }
        for (name, value) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name == "BAKU_LIB_DIR" && value == "/app/lib" {
                continue;
            }
            if name.to_ascii_uppercase().starts_with("BAKU_") {
                bail!("environment still carries {name}");
            }
        }
        for name in [
            "HOME",
            "TMPDIR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            if let Some(value) = std::env::var_os(name) {
                let path = PathBuf::from(value);
                if !path.starts_with("/jobs")
                    || path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    bail!(
                        "{name} points outside the private scratch: {}",
                        path.display()
                    );
                }
            }
        }
        if let Ok(current) = std::env::current_dir()
            && (current.starts_with("/home") || current.starts_with("/root"))
        {
            bail!(
                "child working directory is a user directory: {}",
                current.display()
            );
        }
        Ok(())
    }

    fn require_paths() -> Result<()> {
        let input_dir = fs::symlink_metadata("/in").context("cannot inspect /in")?;
        if input_dir.file_type().is_symlink() || !input_dir.is_dir() {
            bail!("/in is not a plain directory");
        }
        let input =
            fs::symlink_metadata(INPUT).with_context(|| format!("cannot inspect {INPUT}"))?;
        if input.file_type().is_symlink() || !input.is_file() {
            bail!("{INPUT} is not a regular file");
        }
        if input.len() == 0 || input.len() > MAX_INPUT_BYTES {
            bail!("{INPUT} is {} bytes, outside the input budget", input.len());
        }
        let output = fs::symlink_metadata(OUTPUT_DIR)
            .with_context(|| format!("cannot inspect {OUTPUT_DIR}"))?;
        if output.file_type().is_symlink() || !output.is_dir() {
            bail!("{OUTPUT_DIR} is not a plain directory");
        }
        Ok(())
    }

    struct Mount {
        id: String,
        point: PathBuf,
        options: String,
        fstype: String,
    }

    fn unescape_mountinfo(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(character) = rest.chars().next() {
            if character == '\\'
                && let Some(code) = rest.get(1..4)
            {
                let escaped = match code {
                    "040" => Some(' '),
                    "011" => Some('\t'),
                    "012" => Some('\n'),
                    "134" => Some('\\'),
                    _ => None,
                };
                if let Some(escaped) = escaped {
                    out.push(escaped);
                    rest = &rest[4..];
                    continue;
                }
            }
            out.push(character);
            rest = &rest[character.len_utf8()..];
        }
        out
    }

    fn mounts() -> Result<Vec<Mount>> {
        let info = fs::read_to_string("/proc/self/mountinfo")
            .context("cannot read /proc/self/mountinfo")?;
        let mut mounts = Vec::new();
        for line in info.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 6 {
                continue;
            }
            let Some(separator) = fields.iter().position(|field| *field == "-") else {
                continue;
            };
            mounts.push(Mount {
                id: fields[0].to_string(),
                point: PathBuf::from(unescape_mountinfo(fields[4])),
                options: fields[5].to_string(),
                fstype: fields
                    .get(separator + 1)
                    .copied()
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        if mounts.is_empty() {
            bail!("no mount entries were visible");
        }
        Ok(mounts)
    }

    fn covering<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
        mounts
            .iter()
            .filter(|mount| path.starts_with(&mount.point))
            .max_by_key(|mount| mount.point.as_os_str().len())
    }

    fn require_mounts() -> Result<()> {
        let mounts = mounts()?;
        let root = covering(&mounts, Path::new("/")).ok_or_else(|| anyhow!("no mount covers /"))?;
        if !root.options.split(',').any(|option| option == "ro")
            && !matches!(root.fstype.as_str(), "tmpfs" | "ramfs")
        {
            bail!(
                "root filesystem is not a private read-only or tmpfs mount ({}, {})",
                root.fstype,
                root.options
            );
        }

        let input =
            covering(&mounts, Path::new(INPUT)).ok_or_else(|| anyhow!("no sealed mount"))?;
        if input.point != Path::new(INPUT) {
            bail!("missing sealed input");
        }
        if !input.options.split(',').any(|option| option == "ro") {
            bail!("/in is not mounted read-only ({})", input.options);
        }
        let output = covering(&mounts, Path::new(OUTPUT))
            .ok_or_else(|| anyhow!("no mount covers {OUTPUT_DIR}"))?;
        if output.point != Path::new(OUTPUT)
            || output.options.split(',').any(|option| option == "ro")
        {
            bail!("{OUTPUT_DIR} is mounted read-only ({})", output.options);
        }
        if input.id == output.id {
            bail!("/in and /out are the same mount");
        }

        // A host /tmp bind must not become writable scratch. A separate /tmp
        // is accepted only as a private tmpfs/ramfs, or when it resolves into
        // the private output tree.
        if fs::symlink_metadata("/tmp").is_ok() {
            let path = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
            let temporary =
                covering(&mounts, &path).ok_or_else(|| anyhow!("no mount covers /tmp"))?;
            if temporary.id != root.id
                && !matches!(temporary.fstype.as_str(), "tmpfs" | "ramfs")
                && !path.starts_with(OUTPUT_DIR)
            {
                bail!(
                    "/tmp is a separate writable {} filesystem",
                    temporary.fstype
                );
            }
        }
        Ok(())
    }

    fn require_no_user_dirs() -> Result<()> {
        for path in ["/home", "/root"] {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    bail!("{path} is a symlink");
                }
                Ok(metadata) if !metadata.is_dir() => {
                    bail!("{path} is not a directory");
                }
                Ok(_) => match fs::read_dir(path) {
                    Ok(mut entries) => {
                        if entries.next().is_some() {
                            bail!("{path} still has visible entries");
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::PermissionDenied => {}
                    Err(error) => {
                        return Err(error).with_context(|| format!("cannot list {path}"));
                    }
                },
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::PermissionDenied
                    ) => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot inspect {path}"));
                }
            }
        }
        if fs::symlink_metadata("/run/user").is_ok() {
            bail!("/run/user is visible inside the render child");
        }
        Ok(())
    }

    pub(super) fn prepare_outputs() -> Result<Prepared> {
        let metadata = fs::symlink_metadata(OUTPUT)?;
        if !metadata.file_type().is_file() || metadata.len() != 0 {
            bail!("sealed output is not a fresh, empty regular file");
        }
        let scratch = PathBuf::from("/jobs/render");
        fs::create_dir(&scratch)?;
        Ok(Prepared { scratch })
    }

    pub(super) fn write_frame(frame: &[u8]) -> Result<()> {
        // Only this precreated inode is writable outside the private tmpfs.
        // The broker accepts it only after a successful exit and a fresh,
        // anchored read of exactly one regular file.
        let mut file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(OUTPUT)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != 0 {
            bail!("unexpected output");
        }
        file.write_all(frame)?;
        file.sync_all()?;
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::OUTPUT_DIR;
    use anyhow::{Result, bail};
    use std::path::Path;

    /// No containment proof exists for this platform, so the child refuses to
    /// start. Linux bubblewrap is the only certified render-child boundary.
    pub(super) struct Prepared;

    impl Prepared {
        pub(super) fn scratch(&self) -> &Path {
            Path::new(OUTPUT_DIR)
        }
    }

    pub(super) fn prove() -> Result<()> {
        bail!("render child requires the Linux bubblewrap containment profile")
    }

    pub(super) fn prepare_outputs() -> Result<Prepared> {
        bail!("render child requires the Linux bubblewrap containment profile")
    }

    pub(super) fn write_frame(_frame: &[u8]) -> Result<()> {
        bail!("render child requires the Linux bubblewrap containment profile")
    }
}
