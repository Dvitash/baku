//! mathutils (Vector, Matrix, Euler, Quaternion, Color) is pure JavaScript on script.run's
//! own first line, next to D and C, so a program calls it without `new` and a flat
//! matrix_world goes straight into Matrix(): m[r][c], .translation, .to_euler(),
//! .decompose(), .inverted() and .toFlat(). The prelude stays one line, so an error in the
//! program is still located on the program's own line.
#![cfg(feature = "script")]

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine, name: &str) -> Self {
        let mut session = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(name),
            cfg: BaConfig::default(),
        };
        session.ok("session.reset", json!({}));
        session
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|e| panic!("{cmd} {params} failed: {e:?}"))
    }

    fn script(&mut self, code: &str) -> Value {
        self.ok("script.run", json!({"code": code, "detail": true}))["result"].clone()
    }
}

/// The floats of a JSON array.
fn floats(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {value}"))
        .iter()
        .map(|v| v.as_f64().unwrap_or_else(|| panic!("not a number: {v}")))
        .collect()
}

/// A JSON array of floats equals `want` within `tol` (mathutils stores float32).
fn assert_floats(out: &Value, key: &str, want: &[f64], tol: f64) {
    let got = floats(&out[key]);
    assert_eq!(got.len(), want.len(), "{key}: {out}");
    for (i, (got, want)) in got.iter().zip(want).enumerate() {
        assert!(
            (got - want).abs() <= tol,
            "{key}[{i}] = {got}, want {want}: {out}"
        );
    }
}

/// Every constructor the prelude puts in scope, called without `new`, plus the `mathutils`
/// namespace itself.
#[test]
fn mathutils_is_a_prelude_global() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-script-math-global");
        let out = s.script(
            r#"const v = Vector([1, 2, 3]);
const e = Euler([0, 0, 1]);
const q = Quaternion([1, 0, 0, 0]);
const c = Color([1, 0, 0]);
const m = Matrix([[1, 0, 0], [0, 1, 0], [0, 0, 1]]);
return {
  v: v.toArray(), v_length: v.length, v_dim: v.dim,
  e: e.toArray(), e_order: e.order,
  q: q.toArray(), q_w: q.w,
  c: c.toArray(), c_rgb: [c.r, c.g, c.b],
  m: m.toArray(), m_size: m.length,
  namespace: mathutils.Vector === Vector && mathutils.Matrix === Matrix
    && mathutils.Euler === Euler && mathutils.Quaternion === Quaternion
    && mathutils.Color === Color,
  bare: typeof Vector === "function" && typeof Matrix === "function",
};"#,
        );
        assert_floats(&out, "v", &[1.0, 2.0, 3.0], 0.0);
        assert_eq!(out["v_dim"], json!(3), "{out}");
        assert_floats(&out, "e", &[0.0, 0.0, 1.0], 0.0);
        assert_eq!(out["e_order"], json!("XYZ"), "{out}");
        assert_floats(&out, "q", &[1.0, 0.0, 0.0, 0.0], 0.0);
        assert!(
            (out["q_w"].as_f64().expect("number") - 1.0).abs() < 1e-9,
            "Quaternion([1,0,0,0]).w: {out}"
        );
        assert_floats(&out, "c", &[1.0, 0.0, 0.0], 0.0);
        assert_floats(&out, "c_rgb", &[1.0, 0.0, 0.0], 0.0);
        assert_eq!(out["m_size"], json!(3), "{out}");
        assert_eq!(out["namespace"], json!(true), "{out}");
        assert_eq!(out["bare"], json!(true), "{out}");
        // Float32 storage: the length is the f32 root, not the f64 one.
        let length = out["v_length"].as_f64().expect("length");
        assert!(
            (length - 14.0f32.sqrt() as f64).abs() < 1e-6,
            "Vector([1,2,3]).length = {length}: {out}"
        );
    });
}

/// Matrix(ob.matrix_world): the shim's flat 16 floats are column-major, so translation,
/// row/column indexing, to_euler, decompose, inverted and toFlat all agree with Blender.
#[test]
fn matrix_reads_a_flat_column_major_matrix_world() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-script-math-matrix");
        let out = s.script(
            r#"const ob = D.objects.new('Probe', null);
C.scene.collection.objects.link(ob);
ob.location = [1, 2, 3];
ob.rotation_euler = [0, 0, Math.PI / 2];
ob.scale = [2, 2, 2];
C.view_layer.update();
const m = Matrix(ob.matrix_world);
const e = m.to_euler();
const [loc, rot, size] = m.decompose();
const back = m.to_3x3().mulv([1, 0, 0]);
const placed = m.mulv([1, 0, 0]);
const identity = m.inverted().matmul(m);
return {
  flat: m.toFlat(),
  size: m.length,
  translation: m.translation.toArray(),
  row0: m[0].toArray(),
  row0_col3: m[0][3],
  row3_col0: m[3][0],
  euler: e.toArray(),
  euler_order: e.order,
  decomposed_loc: loc.toArray(),
  decomposed_quat: rot.toArray(),
  decomposed_size: size.toArray(),
  x_axis_world: back.toArray(),
  x_axis_placed: placed.toArray(),
  identity: identity.toFlat(),
  determinant: m.determinant(),
};"#,
        );
        // Column-major: the translation is [12..15], and the X axis (2 * +Y) is [0..3].
        let flat = floats(&out["flat"]);
        assert_eq!(flat.len(), 16, "{out}");
        for (i, want) in [0.0, 2.0, 0.0, 0.0].iter().enumerate() {
            assert!((flat[i] - want).abs() < 1e-5, "flat[{i}]: {out}");
        }
        assert!((flat[12] - 1.0).abs() < 1e-5, "{out}");
        assert!((flat[13] - 2.0).abs() < 1e-5, "{out}");
        assert!((flat[14] - 3.0).abs() < 1e-5, "{out}");
        assert_eq!(out["size"], json!(4), "{out}");
        assert_floats(&out, "translation", &[1.0, 2.0, 3.0], 1e-5);
        // m[r][c] is a row-major read of the column-major storage: row 0 is the X axis and
        // the translation's X in the last column; row 3 is the flat bottom row.
        assert_floats(&out, "row0", &[0.0, -2.0, 0.0, 1.0], 1e-5);
        assert!(
            (out["row0_col3"].as_f64().expect("number") - 1.0).abs() < 1e-5,
            "{out}"
        );
        assert!(
            out["row3_col0"].as_f64().expect("number").abs() < 1e-5,
            "{out}"
        );
        assert_floats(
            &out,
            "euler",
            &[0.0, 0.0, std::f64::consts::FRAC_PI_2],
            1e-5,
        );
        assert_eq!(out["euler_order"], json!("XYZ"), "{out}");
        assert_floats(&out, "decomposed_loc", &[1.0, 2.0, 3.0], 1e-5);
        assert_floats(&out, "decomposed_size", &[2.0, 2.0, 2.0], 1e-5);
        assert_floats(&out, "x_axis_world", &[0.0, 2.0, 0.0], 1e-5);
        // A 4x4 mulv of a 3-vector is an affine transform: the translation comes along.
        assert_floats(&out, "x_axis_placed", &[1.0, 4.0, 3.0], 1e-5);
        assert!(
            (out["determinant"].as_f64().expect("number") - 8.0).abs() < 1e-4,
            "{out}"
        );
        // inverted() * m is the identity, and decompose() gives the Z turn's quaternion.
        let identity = floats(&out["identity"]);
        for (i, value) in identity.iter().enumerate() {
            let want = if i % 5 == 0 { 1.0 } else { 0.0 };
            assert!(
                (value - want).abs() < 1e-4,
                "identity[{i}] = {value}: {out}"
            );
        }
        let quat = floats(&out["decomposed_quat"]);
        assert!(
            (quat[0] - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-5,
            "{out}"
        );
        assert!(quat[1].abs() < 1e-5 && quat[2].abs() < 1e-5, "{out}");
        assert!(
            (quat[3] - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-5,
            "{out}"
        );
    });
}

/// The static builders an agent places a rig with: LocRotScale takes an Euler, a Quaternion
/// or a Matrix, and Euler, Quaternion and Color convert into each other.
#[test]
fn matrix_statics_and_euler_quaternion_color_round_trip() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-script-math-statics");
        let out = s.script(
            r#"const euler = Euler([0, 0, 0]);
const quat = Quaternion([1, 0, 0, 0]);
const lrs = Matrix.LocRotScale([1, 2, 3], euler, [2, 2, 2]);
const lrs_q = Matrix.LocRotScale([1, 2, 3], quat, [2, 2, 2]);
const turn = Matrix.Rotation(Math.PI / 2, 4, 'Z');
const basis = Matrix.Translation([4, 0, 0]).matmul(turn);
const q = Quaternion([0, 0, 1], Math.PI / 2);
const e = q.to_euler();
const turned = Euler([0, 0, 0]).rotate(q);
const c = Color([0.5, 0.25, 0.125]);
const hsv = [c.h, c.s, c.v];
const linear = c.from_srgb_to_scene_linear();
const scaled = Matrix.Scale([2, 3, 4], 4).toFlat();
return {
  lrs_translation: lrs.translation.toArray(),
  lrs_scale: [lrs.col(0).length, lrs.col(1).length, lrs.col(2).length],
  lrs_q_flat: lrs_q.toFlat(),
  lrs_flat: lrs.toFlat(),
  basis: basis.mulv([0, 0, 0]).toArray(),
  euler: e.toArray(),
  euler_turned: turned.toArray(),
  quat_of_euler: Euler([0, 0, Math.PI / 2]).to_quaternion().toArray(),
  color: c.toArray(),
  hsv: hsv,
  linear: linear.toArray(),
  scaled: scaled,
  rotation_3x3: Matrix.Rotation(Math.PI / 2, 3, 'X').to_3x3().toFlat(),
};"#,
        );
        assert_floats(&out, "lrs_translation", &[1.0, 2.0, 3.0], 1e-6);
        assert_floats(&out, "lrs_scale", &[2.0, 2.0, 2.0], 1e-6);
        // An Euler and a Quaternion of no rotation place the same matrix.
        assert_floats(&out, "lrs_q_flat", &floats(&out["lrs_flat"]), 0.0);
        assert_floats(&out, "basis", &[4.0, 0.0, 0.0], 1e-5);
        assert_floats(
            &out,
            "euler",
            &[0.0, 0.0, std::f64::consts::FRAC_PI_2],
            1e-5,
        );
        assert_floats(
            &out,
            "euler_turned",
            &[0.0, 0.0, std::f64::consts::FRAC_PI_2],
            1e-5,
        );
        assert_floats(
            &out,
            "quat_of_euler",
            &[
                std::f64::consts::FRAC_1_SQRT_2,
                0.0,
                0.0,
                std::f64::consts::FRAC_1_SQRT_2,
            ],
            1e-5,
        );
        assert_floats(&out, "color", &[0.5, 0.25, 0.125], 0.0);
        // RGB(0.5, 0.25, 0.125) is hue 20 degrees, saturation 0.75, value 0.5.
        assert_floats(&out, "hsv", &[20.0 / 360.0, 0.75, 0.5], 1e-5);
        // sRGB 0.5 (and 0.25, 0.125) to scene linear.
        assert_floats(
            &out,
            "linear",
            &[0.214_041_1, 0.050_876_1, 0.014_349_9],
            1e-5,
        );
        // Matrix.Scale([2, 3, 4], 4) puts each factor on its own diagonal entry.
        let scaled = floats(&out["scaled"]);
        assert_eq!(scaled.len(), 16, "{out}");
        for (i, want) in [(0, 2.0), (5, 3.0), (10, 4.0), (15, 1.0)] {
            assert!((scaled[i] - want).abs() < 1e-6, "scaled[{i}]: {out}");
        }
        assert_floats(
            &out,
            "rotation_3x3",
            &[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -1.0, 0.0],
            1e-6,
        );
    });
}

/// The prelude is one line above the program, so a failure inside the program is reported at
/// the program's own line — the first line included.
#[test]
fn a_program_failure_keeps_the_programs_own_line() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-script-math-lines");
        let err = s
            .call("script.run", json!({"code": "throw new Error('boom');"}))
            .expect_err("a thrown error is a failed run");
        let details = err.details.as_ref().expect("details");
        assert_eq!(details["line"], json!(1), "{err:?}");
        let err = s
            .call(
                "script.run",
                json!({"code": "const v = Vector([1, 2, 3]);\nthrow new Error('boom');"}),
            )
            .expect_err("a thrown error is a failed run");
        let details = err.details.as_ref().expect("details");
        assert_eq!(details["line"], json!(2), "{err:?}");
        // A refused call inside the program keeps the program's line too.
        let out = s
            .call(
                "script.run",
                json!({"code": "const v = Vector([1, 2, 3]);\nawait ba.scene.inspect({detail: 'no'});\nreturn 1;"}),
            )
            .expect_err("a bad parameter is a failed run");
        assert_eq!(
            out.details.as_ref().expect("details")["line"],
            json!(2),
            "{out:?}"
        );
    });
}

/// bpy's `Matrix.to_translation()` and `.to_scale()`, `m.matmul(v)` with a Vector, an array
/// or a live location proxy (all mulv), and `Vector(number)`: refused with a clear message
/// rather than a one-element vector that only fails later.
#[test]
fn matrix_translation_scale_and_vector_products() {
    shared_engine(false, |eng| {
        let mut s = Session::new(eng, "teartest-script-math-affine");
        let out = s.script(
            r#"const m = Matrix.Translation([1, 2, 3]).matmul(Matrix.Diagonal([2, 3, 4]).to_4x4());
const ob = D.objects.new('affine_probe', null);
C.scene.collection.objects.link(ob);
ob.location = [1, 0, 0];
const by_vector = m.matmul(Vector([1, 0, 0]));
const by_array = m.matmul([1, 0, 0]);
const by_proxy = m.matmul(ob.location);
let scalar = null;
try { Vector(3); } catch (e) { scalar = e.message; }
let bad = null;
try { m.matmul(2); } catch (e) { bad = e.message; }
return {
  translation: m.to_translation().toArray(),
  scale: m.to_scale().toArray(),
  by_vector: by_vector.toArray(),
  by_array: by_array.toArray(),
  by_proxy: by_proxy.toArray(),
  numbers: Vector(1, 2, 3).toArray(),
  scalar,
  bad,
};"#,
        );
        assert_floats(&out, "translation", &[1.0, 2.0, 3.0], 1e-6);
        assert_floats(&out, "scale", &[2.0, 3.0, 4.0], 1e-6);
        // 2 * X plus the translation.
        assert_floats(&out, "by_vector", &[3.0, 2.0, 3.0], 1e-6);
        assert_floats(&out, "by_array", &[3.0, 2.0, 3.0], 1e-6);
        assert_floats(&out, "by_proxy", &[3.0, 2.0, 3.0], 1e-6);
        assert_floats(&out, "numbers", &[1.0, 2.0, 3.0], 0.0);
        let scalar = out["scalar"].as_str().unwrap_or_else(|| panic!("{out}"));
        assert!(
            scalar.contains("Vector expects an array or numbers") && scalar.contains("got 3"),
            "Vector(3): {out}"
        );
        let bad = out["bad"].as_str().unwrap_or_else(|| panic!("{out}"));
        assert!(
            bad.contains("expected a Matrix or a vector"),
            "matmul(2): {out}"
        );
    });
}
