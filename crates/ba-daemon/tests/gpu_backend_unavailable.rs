//! A daemon asked for the GPU (BAKU_GPU=1) on a machine where no GPU backend comes up boots GPU-free
//! instead of crashing, whatever its first command: here session.open of a saved .blend, then a
//! Cycles render on the CPU; session.info says the GPU is off, EEVEE is refused as in any GPU-free
//! session, and it exits cleanly. Two ways Vulkan fails: the loader finds no driver (a container
//! without the GPU's userspace), and a driver that loads but fails vkCreateInstance (a stub ICD
//! built here; QA's lavapipe on Rocky 8 fails the same way). Touches no GPU: no real Vulkan driver
//! loads, and a GPU-free daemon never probes Cycles' GPU devices.

use ba_supervisor::SessionClient;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A Vulkan ICD that loads, negotiates the loader interface and fails every vkCreateInstance.
const FAILING_ICD: &str = r#"
#include <string.h>
typedef int VkResult;
typedef void (*Fn)(void);
static VkResult create_instance(const void *info, const void *alloc, void **instance)
{
  return -3; /* VK_ERROR_INITIALIZATION_FAILED */
}
static VkResult instance_extensions(const char *layer, unsigned *count, void *properties)
{
  *count = 0;
  return 0;
}
static VkResult instance_version(unsigned *version)
{
  *version = (1u << 22) | (3u << 12);
  return 0;
}
__attribute__((visibility("default"))) VkResult vk_icdNegotiateLoaderICDInterfaceVersion(unsigned *v)
{
  if (*v > 5) *v = 5;
  return 0;
}
__attribute__((visibility("default"))) Fn vk_icdGetInstanceProcAddr(void *instance, const char *name)
{
  if (!strcmp(name, "vkCreateInstance")) return (Fn)create_instance;
  if (!strcmp(name, "vkEnumerateInstanceExtensionProperties")) return (Fn)instance_extensions;
  if (!strcmp(name, "vkEnumerateInstanceVersion")) return (Fn)instance_version;
  return 0;
}
"#;

struct Daemon {
    child: Child,
    client: SessionClient,
    log: PathBuf,
}

/// ba-daemon for `session` under `root`, with `env` added and `args`, answering.
fn start(root: &Path, session: &str, env: &[(&str, OsString)], args: &[&str]) -> Daemon {
    // Short: socket paths must fit in 100 bytes.
    let socket =
        std::env::temp_dir().join(format!("ba-gpuu-{}-{session}.sock", std::process::id()));
    let log = root.join(format!("{session}.log"));
    let file = std::fs::File::create(&log).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ba-daemon"));
    command
        .env("BAKU_RUNTIME_DIR", root.join("rt"))
        .env("BAKU_TOKEN", "t")
        .env_remove("BAKU_GPU")
        .args(["--session", session, "--idle-shutdown", "0", "--socket"])
        .arg(&socket)
        .args(args)
        .stdin(Stdio::null())
        .stdout(file.try_clone().unwrap())
        .stderr(file);
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("start ba-daemon");
    let client = SessionClient::new(socket, "t");
    let started = Instant::now();
    while client.ping().is_err() {
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "ba-daemon exited during boot ({status}): {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "ba-daemon never answered"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Daemon { child, client, log }
}

impl Daemon {
    fn call(&self, cmd: &str, params: Value) -> Value {
        self.client.call(cmd, params).unwrap_or_else(|e| {
            panic!(
                "{cmd}: {e}; log: {}",
                std::fs::read_to_string(&self.log).unwrap_or_default()
            )
        })
    }

    fn stop(mut self) {
        self.call("session.shutdown", json!({}));
        let status = self.child.wait().unwrap();
        assert!(
            status.success(),
            "ba-daemon exited with {status}: {}",
            std::fs::read_to_string(&self.log).unwrap_or_default()
        );
    }
}

/// A saved .blend with a Cycles scene (a cube, a camera, a light), made by a GPU-free daemon.
fn saved_blend(root: &Path) -> PathBuf {
    let blend = root.join("scene.blend");
    let daemon = start(root, "make", &[], &["--no-gpu"]);
    daemon.call(
        "script.run",
        json!({"code": "const sc = C.scene;
for (const o of [...D.objects]) D.objects.remove(o, {do_unlink: true});
await bpy.ops.mesh.primitive_cube_add({size: 2});
const cam = D.objects.new('Cam', D.cameras.new('Cam'));
sc.collection.objects.link(cam);
cam.location = [4, -4, 3];
cam.rotation_euler = [1.1, 0, 0.785];
sc.camera = cam;
sc.collection.objects.link(D.objects.new('Key', D.lights.new('Key', 'SUN')));
sc.render.engine = 'CYCLES';
sc.cycles.samples = 1;
sc.render.resolution_x = 32;
sc.render.resolution_y = 18;"}),
    );
    daemon.call("session.save", json!({"path": blend}));
    daemon.stop();
    blend
}

/// BAKU_GPU=1 with `vulkan` as the Vulkan loader's driver list: session.open first, then the rest.
fn runs_gpu_free(root: &Path, vulkan: &Path) {
    let blend = saved_blend(root);
    let daemon = start(
        root,
        "gpu",
        &[
            ("BAKU_GPU", "1".into()),
            ("VK_ICD_FILENAMES", vulkan.into()),
            ("VK_DRIVER_FILES", vulkan.into()),
        ],
        &[],
    );
    daemon.call("session.open", json!({"path": blend}));
    let info = daemon.call("session.info", json!({}));
    assert_eq!(info["gpu"]["enabled"], false, "{info}");
    let png = root.join("frame.png");
    let frame = daemon.call("render.frame", json!({"path": png}));
    assert_eq!(frame["device"], "CPU", "{frame}");
    assert!(png.is_file(), "{frame}");
    let eevee = daemon
        .client
        .call(
            "render.frame",
            json!({"path": root.join("eevee.png"), "engine": "BLENDER_EEVEE"}),
        )
        .unwrap_err();
    assert!(
        matches!(&eevee, ba_supervisor::SupervisorError::Remote(body) if body.code == ba_supervisor::ba_protocol::ErrorCode::InvalidState),
        "{eevee:?}"
    );
    daemon.stop();
}

fn temp_root(tag: &str) -> PathBuf {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn a_gpu_daemon_without_a_vulkan_driver_runs_gpu_free() {
    let root = temp_root("novk");
    runs_gpu_free(&root, &root.join("no-driver.json"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_gpu_daemon_whose_vulkan_driver_fails_runs_gpu_free() {
    let root = temp_root("badvk");
    let source = root.join("icd.c");
    std::fs::write(&source, FAILING_ICD).unwrap();
    let library = root.join("libfailing_icd.so");
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&library)
        .arg(&source)
        .status()
        .expect("run cc");
    assert!(built.success());
    let manifest = root.join("failing_icd.json");
    std::fs::write(
        &manifest,
        json!({"file_format_version": "1.0.0", "ICD": {"library_path": library, "api_version": "1.3.0"}})
            .to_string(),
    )
    .unwrap();
    runs_gpu_free(&root, &manifest);
    let _ = std::fs::remove_dir_all(&root);
}
