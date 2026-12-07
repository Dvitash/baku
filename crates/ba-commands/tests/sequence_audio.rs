//! render.sequence audio: the encode_mp4 video gets the audio file muxed in as AAC, padded or
//! cut to exactly the frames' length at the scene's rational frame rate (fps / fps_base), checked
//! with ffprobe. Cycles CPU at 32x18, so it runs without a GPU; needs ffmpeg and ffprobe on PATH.

use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::shared_engine;
use serde_json::{Value, json};
use std::path::Path;

const SCENE: &str = r#"
import bpy
sc = bpy.context.scene
bpy.ops.mesh.primitive_cube_add()
cam = bpy.data.objects.new("Cam", bpy.data.cameras.new("Cam"))
sc.collection.objects.link(cam)
cam.location = (4, -4, 3)
cam.rotation_euler = (1.1, 0, 0.785)
sc.camera = cam
"#;

/// A mono 16-bit PCM WAV of `seconds` of a 440 Hz tone.
fn write_wav(path: &Path, rate: u32, seconds: f64) {
    let samples = (rate as f64 * seconds) as u32;
    let mut bytes = Vec::new();
    let data_len = samples * 2;
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..samples {
        let t = i as f64 / rate as f64;
        let v = ((t * 440.0 * std::f64::consts::TAU).sin() * 8000.0) as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

/// ffprobe's streams of `video`: (codec, duration in seconds, r_frame_rate).
fn probe(video: &Path) -> Vec<(String, f64, String)> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,duration,r_frame_rate",
        ])
        .args(["-of", "json"])
        .arg(video)
        .output()
        .expect("ffprobe on PATH");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["codec_name"].as_str().unwrap().to_string(),
                s["duration"].as_str().unwrap().parse().unwrap(),
                s["r_frame_rate"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn audio_is_muxed_frame_exact_at_the_scene_frame_rate() {
    shared_engine(false, |eng| {
        let handlers = HandlerRegistry::new();
        let specs = SpecRegistry::load_all();
        let mut state = SessionState::new("teartest-sequence-audio");
        let mut cfg = BaConfig {
            gpu: ba_protocol::GpuMode::Off,
            cycles_device: "CPU".into(),
            ..BaConfig::default()
        };
        let mut call = |cmd: &str, params: Value| -> Result<Value, CommandError> {
            handlers.dispatch(cmd, &params, eng, &mut state, &mut cfg, &specs)
        };
        let dir = std::env::temp_dir().join(format!("ba_sequence_audio_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        call("session.reset", json!({"width": 32, "height": 18})).unwrap();
        let setup = eng.python_exec(SCENE).expect("scene setup");
        assert!(!setup.contains("Traceback"), "scene setup failed: {setup}");
        call(
            "render.configure",
            json!({"engine": "CYCLES", "cycles_device": "CPU", "samples": 1}),
        )
        .unwrap();
        // 23.976 fps: 12 frames last 12 * 1001 / 24000 s.
        call(
            "rna.set",
            json!({"path": "scene.render.fps_base", "value": 1.001}),
        )
        .unwrap();
        let expected = 12.0 * 1001.0 / 24000.0;

        let short = dir.join("short.wav");
        let long = dir.join("long.wav");
        write_wav(&short, 48000, 0.2);
        write_wav(&long, 44100, 2.0);
        for (audio, rate) in [(&short, 48000.0), (&long, 44100.0)] {
            let video = dir.join("shot.mp4");
            call(
                "render.sequence",
                json!({"out_dir": dir.join("frames"), "frame_start": 1, "frame_end": 12,
                       "encode_mp4": video, "audio": audio}),
            )
            .unwrap_or_else(|e| panic!("render.sequence with {}: {e:?}", audio.display()));
            let streams = probe(&video);
            let (_, video_s, fps) = streams.iter().find(|s| s.0 == "h264").unwrap();
            let (_, audio_s, _) = streams.iter().find(|s| s.0 == "aac").unwrap();
            assert_eq!(fps, "24000/1001");
            assert!((video_s - expected).abs() < 1e-6, "video {video_s} s");
            // Padded (short) or cut (long) to the frames' length, to the sample.
            assert!(
                (audio_s - expected).abs() <= 1.0 / rate + 1e-6,
                "{}: audio {audio_s} s, expected {expected}",
                audio.display()
            );
        }

        let error = call(
            "render.sequence",
            json!({"out_dir": dir.join("frames"), "audio": short}),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationError, "{error:?}");
        let error = call(
            "render.sequence",
            json!({"out_dir": dir.join("frames"), "encode_mp4": "x.mp4", "audio": dir.join("missing.wav")}),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}
