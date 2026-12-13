//! Native containment and pixel parity through the installed renderer.
#![cfg(all(feature = "farm", feature = "script"))]

use ba_commands::{
    HandlerRegistry, SessionState, handlers::render::render_farm_unit, render_export,
};
use ba_farm::{Device, Product, Recipe, Unit, sandbox};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
#[cfg(unix)]
use std::process::Stdio;
use std::{fs, path::Path};

fn prepare<'a>(engine: &'a BlenderEngine, device: &str) -> impl FnMut(&str, Value) -> Value + 'a {
    let commands = HandlerRegistry::new();
    let specs = SpecRegistry::load_all();
    let mut state = SessionState::new("farm-child");
    let mut config = BaConfig::default();
    let mut edit = move |cmd: &str, params: Value| {
        commands
            .dispatch(cmd, &params, engine, &mut state, &mut config, &specs)
            .unwrap()
    };
    edit("session.reset", json!({"width":256,"height":144}));
    edit(
        "script.run",
        json!({"params":{"device":device}, "code":r#"
        const sc=C.scene;
        sc.render.engine='CYCLES';
        sc.cycles.device=params.device;
        sc.cycles.use_denoising=false;
        sc.render.dither_intensity=0;
        const cam=D.objects.new('Cam', D.cameras.new('Cam'));
        sc.collection.objects.link(cam);
        cam.location=[4,-4,3];
        cam.rotation_euler=Vector([0,0,0]).sub(cam.location).to_track_quat('-Z','Y').to_euler();
        sc.camera=cam;
        await bpy.ops.mesh.primitive_cube_add({size:1.4});
        const light=D.objects.new('Key',D.lights.new('Key','POINT'));
        sc.collection.objects.link(light);
        light.data.energy=800;
        light.location=[3,-2,4];
        return true;"#}),
    );
    edit
}

// A container can prohibit nested user namespaces. Verify the kernel's
// refusal independently; a broken farm launcher alone must never count as
// an unsupported host.
#[cfg(target_os = "linux")]
fn namespaces_denied() -> bool {
    let probe = std::process::Command::new("/usr/bin/bwrap")
        .args([
            "--unshare-user",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--",
            "/usr/bin/true",
        ])
        .env_clear()
        .output()
        .unwrap();
    !probe.status.success()
        && String::from_utf8_lossy(&probe.stderr)
            .contains("No permissions to create a new namespace")
}

fn cpu_child(dir: &Path, scene: &[u8], task: &Value) -> Option<Vec<u8>> {
    let daemon = Path::new(env!("CARGO_BIN_EXE_ba-daemon"));
    let library = blender_sys::loaded_lib_path();
    let lib = library.parent().unwrap();
    let input = dir.join("scene.blend");
    fs::write(&input, scene).unwrap();
    let output = dir.join("out");
    #[cfg(unix)]
    {
        let launch = sandbox::command(daemon, lib, &input, &output, Device::Cpu);
        #[cfg(target_os = "linux")]
        if !sandbox::available(Device::Cpu) && namespaces_denied() {
            assert!(
                launch.is_err(),
                "a refused namespace must not produce a command"
            );
            assert!(!output.exists(), "a refused launch must not create a frame");
            eprintln!("kernel denied a user namespace: checked fail-closed refusal");
            return None;
        }
        let mut child = launch.unwrap().stdin(Stdio::piped()).spawn().unwrap();
        let mut owner = child.stdin.take().unwrap();
        ba_protocol::write_frame(&mut owner, task).unwrap();
        let result = child.wait_with_output().unwrap();
        drop(owner);
        assert!(
            result.status.success(),
            "{}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        );
        Some(sandbox::read_output(&output).unwrap())
    }
    #[cfg(windows)]
    {
        use std::time::{Duration, Instant};
        fs::create_dir(&output).unwrap();
        let mut job =
            sandbox::windows::Job::spawn(daemon, lib, &input, &output, Device::Cpu).unwrap();
        job.start(&ba_protocol::encode_frame(task).unwrap())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(success) = job.try_wait().unwrap() {
                assert!(success, "AppContainer renderer refused unit");
                break;
            }
            assert!(Instant::now() < deadline, "AppContainer renderer timed out");
            std::thread::sleep(Duration::from_millis(30));
        }
        Some(sandbox::read_output(&output).unwrap())
    }
}

fn reference_task() -> Value {
    let recipe = Recipe {
        device: Device::Cpu,
        product: Product::Sequence,
        width: 64,
        height: 64,
        percentage: 100,
        samples: 1,
    };
    let unit = Unit {
        ordinal: 0,
        frame: 1,
        recipe_index: 0,
    };
    json!({"recipe":recipe,"unit":unit,"probe":true})
}

#[test]
fn desktop_process_even_with_a_valid_probe_is_refused_before_blender_init() {
    let temp = tempfile::tempdir().unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    ba_protocol::write_frame(&mut writer, &reference_task()).unwrap();
    drop(writer);
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_ba-daemon"))
        .arg("--render-child")
        .current_dir(temp.path())
        .stdin(reader)
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(1), "{message}");
    assert!(
        message.contains("not bubblewrap's init")
            || message.contains("missing syscall filter")
            || message.contains("missing Seatbelt")
            || message.contains("not in an AppContainer"),
        "{message}"
    );
    assert!(!temp.path().join(sandbox::FRAME_FILE).exists());
}

#[cfg(windows)]
#[test]
fn windows_contained_cycles_reference() {
    let temp = tempfile::tempdir().unwrap();
    let png = cpu_child(temp.path(), b"baku/reference/1", &reference_task()).unwrap();
    ba_farm::png::validate(&png, [64, 64]).unwrap();
}

#[test]
fn cpu_child_enforces_containment_pixel_parity_and_export_policy() {
    let root = tempfile::tempdir().unwrap();
    let engine = BlenderEngine::init_default(false).unwrap();
    let mut edit = prepare(&engine, "CPU");
    let before = edit("session.info", json!({"digest":true}));
    let scene = render_export::seal(&engine, root.path()).expect("valid self-contained export");
    let after = edit("session.info", json!({"digest":true}));
    for key in ["digest", "dirty", "filepath", "snapshots_count"] {
        assert_eq!(before[key], after[key], "{key}");
    }
    for product in [Product::Sequence, Product::Tile] {
        let recipe = Recipe {
            product,
            device: Device::Cpu,
            width: 256,
            height: 144,
            percentage: 100,
            samples: 4,
        };
        let unit = Unit {
            ordinal: 1,
            frame: 3,
            recipe_index: 0,
        };
        let dir = root.path().join(format!("{product:?}"));
        fs::create_dir(&dir).unwrap();
        let remote = cpu_child(&dir, &scene, &json!({"recipe":recipe,"unit":unit}));
        let home = render_farm_unit(
            &engine,
            recipe,
            unit,
            &root.path().join(format!("home-{product:?}")),
        )
        .unwrap();
        let checked = ba_farm::png::canonical(&home, [256, 144]).unwrap();
        if let Some(remote) = remote {
            assert!(
                ba_farm::png::canonical(&remote, [256, 144]).unwrap() == checked,
                "child pixels changed"
            );
        }
        fs::write(root.path().join("outside.png"), checked).unwrap();
    }
    edit(
        "script.run",
        json!({"code":"D.images.load(params.path); return true;","params":{"path":root.path().join("outside.png")}}),
    );
    let error = render_export::seal(&engine, root.path()).unwrap_err();
    assert_eq!(error, render_export::ASSET_OUTSIDE_ROOT);
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires exclusive local Metal test capacity"]
async fn contained_metal_reference() {
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        process::Command,
        time::timeout,
    };

    assert_eq!(std::env::var("BAKU_GPU").as_deref(), Ok("1"));
    let root = tempfile::tempdir().unwrap();
    let work = root.path().canonicalize().unwrap();
    // This process never initializes a GPU. Only the Seatbelt child does.
    let scene = {
        let engine = BlenderEngine::init_default(false).unwrap();
        let _editor = prepare(&engine, "GPU");
        render_export::seal(&engine, &work).unwrap()
    };
    let input = work.join("scene.blend");
    fs::write(&input, b"baku/reference/1").unwrap();
    let output = work.join("out");
    let library = blender_sys::loaded_lib_path();
    let daemon = Path::new(env!("CARGO_BIN_EXE_ba-daemon"));
    let recipe = Recipe {
        device: Device::Metal,
        product: Product::Sequence,
        width: 64,
        height: 64,
        percentage: 100,
        samples: 1,
    };
    let unit = Unit {
        ordinal: 0,
        frame: 1,
        recipe_index: 0,
    };
    let command = sandbox::command(
        daemon,
        library.parent().unwrap(),
        &input,
        &output,
        Device::Metal,
    )
    .unwrap();
    let mut child = Command::from(command)
        .kill_on_drop(true)
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut requests = child.stdin.take().unwrap();
    let mut replies = child.stdout.take().unwrap();
    let production = Recipe {
        width: 128,
        height: 72,
        ..recipe
    };
    for (probe, recipe, unit) in [
        (true, recipe, unit),
        (false, production, unit),
        (
            false,
            production,
            Unit {
                ordinal: 1,
                frame: 2,
                ..unit
            },
        ),
    ] {
        let request = ba_protocol::encode_frame(&json!({
            "recipe":recipe, "unit":unit, "probe":probe, "retain":true
        }))
        .unwrap();
        requests.write_all(&request).await.unwrap();
        let reply: Value = timeout(Duration::from_secs(600), async {
            let len = replies.read_u32().await.unwrap();
            assert!((1..=2048).contains(&len));
            let mut bytes = vec![0; len as usize];
            replies.read_exact(&mut bytes).await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        })
        .await
        .expect("no Metal receipt");
        assert_eq!(reply["unit"], json!(unit));
        let start = reply["started_us"].as_u64().unwrap();
        assert!(start > 0 && reply["ended_us"].as_u64().unwrap() >= start);
        let image = sandbox::read_output(&output).unwrap();
        ba_farm::png::validate(&image, recipe.dimensions().unwrap()).unwrap();
        fs::remove_file(output.join(sandbox::FRAME_FILE)).unwrap();
        if probe {
            // Only the broker can replace the trusted warm-up placeholder.
            fs::write(&input, &scene).unwrap();
        }
    }
    drop(requests);
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("orphaned Metal child")
        .unwrap();
    assert_eq!(status.code(), Some(125), "child must stop on parent EOF");
}
