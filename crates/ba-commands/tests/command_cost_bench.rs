//! Per-call cost of scene-changing commands on 20, 200 and 1,000-object scenes, called directly
//! and inside script.run, with the evaluation they leave pending flushed by one read at the
//! end. Prints a table; run with
//! `cargo test --release -p ba-commands --features script --test command_cost_bench -- --ignored --nocapture`.
//! GPU-free.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::time::Instant;

struct Harness {
    eng: BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl Harness {
    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                &self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    /// n cubes F0.. in a grid, an empty Ctl with a custom property and a material M0.
    fn scene(&mut self, n: usize) {
        self.ok("session.reset", json!({}));
        let code = format!(
            "import bpy\nD = bpy.data\ncol = bpy.context.scene.collection\nme = D.meshes.new('M')\nme.from_pydata([(0,0,0),(1,0,0),(1,1,0),(0,1,0)], [], [(0,1,2,3)])\nfor i in range({n}):\n    ob = D.objects.new(f'F{{i}}', me.copy())\n    ob.location = (i % 50, i // 50, 0)\n    col.objects.link(ob)\nctl = D.objects.new('Ctl', None)\nctl['lift'] = 0.5\ncol.objects.link(ctl)\nD.materials.new('M0')\nresult = 1"
        );
        self.ok("python.exec", json!({"code": code}));
        self.ok("scene.inspect", json!({}));
    }
}

/// A measured command: label, command, params for call i.
type Measured = (&'static str, &'static str, fn(usize) -> Value);

fn commands() -> Vec<Measured> {
    vec![
        (
            "object.create",
            "object.create",
            |i| json!({"type": "cube", "name": format!("C{i}"), "location": [i as f64, 5.0, 0.0]}),
        ),
        (
            "object.transform",
            "object.transform",
            |i| json!({"name": format!("F{i}"), "location": [i as f64, 1.0, 0.0]}),
        ),
        ("rig.drive", "rig.drive", |i| {
            json!({"object": format!("C{i}"), "data_path": "location", "index": 2, "expression": "lift * 2",
            "variables": [{"name": "lift", "type": "SINGLE_PROP", "target": "Ctl", "data_path": "[\"lift\"]"}]})
        }),
        ("anim.keyframe (10 keys)", "anim.keyframe", |i| {
            json!({"object": format!("F{i}"), "data_path": "location", "index": 1,
            "keys": (0..10).map(|k| json!([1 + k * 5, k as f64 * 0.1, "BEZIER"])).collect::<Vec<_>>()})
        }),
        (
            "material.assign",
            "material.assign",
            |i| json!({"object": format!("F{i}"), "material": "M0"}),
        ),
        (
            "modifier.add",
            "modifier.add",
            |i| json!({"object": format!("F{i}"), "type": "BEVEL", "props": {"width": 0.02}}),
        ),
    ]
}

const CALLS: usize = 20;

#[test]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
fn scene_changing_command_cost() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-command-cost-bench"),
        cfg: BaConfig::default(),
    };
    println!(
        "{:<24} {:>8} {:>12} {:>12} {:>12}",
        "command", "objects", "direct ms", "script ms", "flush ms"
    );
    for n in [20usize, 200, 1000] {
        for (label, cmd, params) in commands() {
            // Direct dispatch: CALLS calls, then the one read that runs the pending evaluation.
            h.scene(n);
            if cmd == "rig.drive" {
                for i in 0..CALLS {
                    h.ok(
                        "object.create",
                        json!({"type": "cube", "name": format!("C{i}")}),
                    );
                }
                h.ok("scene.inspect", json!({}));
            }
            let started = Instant::now();
            for i in 0..CALLS {
                h.ok(cmd, params(i));
            }
            let direct = started.elapsed().as_secs_f64() * 1000.0 / CALLS as f64;
            let started = Instant::now();
            h.ok("rna.get", json!({"path": "scene.frame_current"}));
            let flush = started.elapsed().as_secs_f64() * 1000.0;

            // The same calls inside one script.run.
            h.scene(n);
            if cmd == "rig.drive" {
                for i in 0..CALLS {
                    h.ok(
                        "object.create",
                        json!({"type": "cube", "name": format!("C{i}")}),
                    );
                }
                h.ok("scene.inspect", json!({}));
            }
            // Less the same script without the calls (VM start, params, loop).
            let calls: Vec<Value> = (0..CALLS).map(params).collect();
            let (ns, name) = cmd.split_once('.').expect("category.command");
            let run = |h: &mut Harness, code: String| {
                let started = Instant::now();
                h.ok(
                    "script.run",
                    json!({"code": code, "params": {"calls": &calls}}),
                );
                started.elapsed().as_secs_f64() * 1000.0
            };
            let empty = run(
                &mut h,
                "for (const p of params.calls) {}\nreturn 0;".to_string(),
            );
            let full = run(
                &mut h,
                format!("for (const p of params.calls) await ba.{ns}.{name}(p);\nreturn 0;"),
            );
            let script = (full - empty) / CALLS as f64;
            println!("{label:<24} {n:>8} {direct:>12.3} {script:>12.3} {flush:>12.2}");
        }
    }
}
