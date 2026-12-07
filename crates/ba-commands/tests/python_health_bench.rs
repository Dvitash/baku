//! Cost of the python health block on a 1,000-object scene and a ~100-object one. Prints the
//! numbers (run with --release --nocapture for representative timings). GPU-free.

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
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    }

    /// Runs `code` as a Python file: the health block belongs to python.run_file.
    fn run(&mut self, code: &str, extra: Value) -> Value {
        let path = std::env::temp_dir().join(format!("ba-health-bench-{}.py", std::process::id()));
        std::fs::write(&path, code).expect("write the script");
        let mut params = json!({"path": path.to_string_lossy()});
        for (k, v) in extra.as_object().into_iter().flatten() {
            params[k] = v.clone();
        }
        self.ok("python.run_file", params)
    }
}

/// n objects: meshes sharing 20 materials (a tenth with a subdivision modifier, a tenth keyed),
/// a tenth driven by a neighbour, plus empties, lights, cameras and text.
fn build(n: usize) -> String {
    format!(
        r#"
D = bpy.data
col = bpy.context.scene.collection
mesh = D.meshes.new('M')
mesh.from_pydata([(0,0,0),(1,0,0),(1,1,0),(0,1,0),(0,0,1),(1,0,1),(1,1,1),(0,1,1)], [], [(0,1,2,3),(4,5,6,7),(0,1,5,4),(1,2,6,5),(2,3,7,6),(3,0,4,7)])
mats = [D.materials.new(f'Mat{{i}}') for i in range(20)]
meshes = []
for i in range(20):
    m = mesh.copy(); m.materials.append(mats[i]); meshes.append(m)
n = {n}
prev = None
for i in range(n):
    k = i % 20
    if k < 16:
        ob = D.objects.new(f'Obj{{i:04}}', meshes[i % 20])
    elif k < 18:
        ob = D.objects.new(f'Empty{{i:04}}', None)
    elif k == 18:
        ob = D.objects.new(f'Light{{i:04}}', D.lights.new(f'L{{i}}', 'POINT'))
    else:
        ob = D.objects.new(f'Text{{i:04}}', D.curves.new(f'T{{i}}', 'FONT'))
    ob.location = (i % 40, i // 40, 0)
    col.objects.link(ob)
    if k == 1:
        ob.modifiers.new('Sub', 'SUBSURF').levels = 1
    if k == 2:
        for f in range(1, 11):
            ob.location.z = f * 0.1
            ob.keyframe_insert('location', index=2, frame=f)
    if k == 3 and prev is not None:
        d = ob.driver_add('location', 2).driver
        d.type = 'SUM'
        v = d.variables.new(); v.targets[0].id = prev; v.targets[0].data_path = 'location.x'
    prev = ob
for i in range(max(1, n // 100)):
    col.objects.link(D.objects.new(f'Cam{{i}}', D.cameras.new(f'C{{i}}')))
"#
    )
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// (median ms without health, median ms with health, median health.ms, median ms of the depsgraph
/// evaluation the next evaluating command pays after a run without health)
fn measure(h: &mut Harness, n: usize) -> (f64, f64, f64, f64) {
    h.ok("session.reset", json!({}));
    let built = h.run(&build(n), json!({"timeout_ms": 120000}));
    assert!(
        built["health"]["counts"]["objects"].as_u64().unwrap() >= n as u64,
        "{}",
        built["health"]
    );
    let (mut off, mut on, mut inner, mut eval) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for i in 0..15 {
        // A small edit each time, like an iteration loop.
        let code = format!("bpy.data.objects['Obj0000'].location.x = {i}");
        let t = Instant::now();
        h.run(&code, json!({"health": false}));
        off.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        h.eng.depsgraph_update().unwrap();
        eval.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        let r = h.run(&code, json!({}));
        on.push(t.elapsed().as_secs_f64() * 1000.0);
        inner.push(r["health"]["elapsed_ms"].as_f64().unwrap());
    }
    (median(off), median(on), median(inner), median(eval))
}

#[test]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
fn health_block_cost_on_1000_objects() {
    let mut h = Harness {
        eng: BlenderEngine::init_default(false).expect("ba_init failed"),
        handlers: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: SessionState::new("teartest-r2-health-bench"),
        cfg: BaConfig::default(),
    };
    for n in [100, 1000] {
        let (off, on, inner, eval) = measure(&mut h, n);
        // Python runs tag every datablock for re-evaluation; health evaluates the depsgraph, so
        // part of its cost is the evaluation the next render/inspect would otherwise pay.
        eprintln!(
            "health bench {n} objects: python.run_file {off:.2} ms without health, {on:.2} ms with \
             (+{:.2} ms; health.ms {inner:.2}); depsgraph evaluation after a run without health \
             {eval:.2} ms",
            on - off
        );
    }
}
