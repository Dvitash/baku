//! Bridge between the upstream test drivers and the native command implementation.
//! See tools/gltf/upstream. No Python export is invoked in this process.
use ba_commands::handlers::asset;
use blender_sys::BlenderEngine;
use serde_json::Value;
use std::io::{self, BufRead};

fn main() {
    let engine = BlenderEngine::init_default(false).expect("initialize Blender");
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).expect("glTF test request");
        engine
            .file_open(request["scene"].as_str().unwrap(), false)
            .expect("open glTF input");
        asset::export_gltf(&engine, &request["options"]).expect("native glTF export");
    }
}
