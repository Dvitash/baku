//! glTF cameras and punctual lights for `asset.export`.
//!
//! Intensities use the add-on's default `SPEC` lighting mode: 683 lm/W, divided by 4π for point
//! and spot lights, with the light's exposure factor applied. `AREA` lights and panoramic
//! cameras have no glTF equivalent and are skipped with a warning. Light shader node trees are
//! not read, so colour and power come from the light data block (and its temperature) alone.

use std::f32::consts::PI;

use serde_json::{Value, json};

use super::{Doc, R, Result};

const WATTS_TO_LUMENS: f32 = 683.0;

/// The steradians of a whole sphere, the divisor turning a point or spot light's power into
/// candela.
const SPHERE: f32 = 4.0 * PI;

/// Writes the camera or punctual light of object `ob` as a child of node `node`.
///
/// Other object types, and cameras or lights glTF cannot represent, are left as plain nodes.
pub(super) fn write(doc: &mut Doc, ob: R, node: usize, scene: R) -> Result<()> {
    match ob.string("type")?.as_str() {
        "CAMERA" => {
            let Some(camera) = camera(doc, &ob.ptr("data")?, scene)? else {
                return Ok(());
            };
            let index = doc.push("cameras", camera);
            doc.root["nodes"][node]["camera"] = json!(index);
            Ok(())
        }
        "LIGHT" => {
            let Some(light) = light(doc, &ob.ptr("data")?)? else {
                return Ok(());
            };
            let index = push_light(doc, light)?;
            doc.root["nodes"][node]["extensions"]["KHR_lights_punctual"] = json!({"light":index});
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The glTF camera of a camera data block, or `None` for a panorama.
fn camera(doc: &mut Doc, data: &R, scene: R) -> Result<Option<Value>> {
    let name = data.string("name")?;
    let render = scene.ptr("render")?;
    let width = (render.int("resolution_x")? as f32 * render.num("pixel_aspect_x")?).max(1e-6);
    let height = (render.int("resolution_y")? as f32 * render.num("pixel_aspect_y")?).max(1e-6);

    let mut camera = match data.string("type")?.as_str() {
        "PERSP" => {
            let yfov = vertical_fov(
                data.num("angle")?,
                width,
                height,
                &data.string("sensor_fit")?,
            );
            let znear = data.num("clip_start")?;
            let zfar = data.num("clip_end")?;
            json!({
                "type": "perspective",
                "perspective": {
                    "aspectRatio": (width / height) as f64,
                    "yfov": yfov as f64,
                    "znear": znear as f64,
                    "zfar": zfar as f64,
                },
            })
        }
        "ORTHO" => {
            // ortho_scale spans the longer side of the frame, as the camera view shows it.
            let scale = data.num("ortho_scale")?;
            let longest = width.max(height);
            let xmag = scale * (width / longest) / 2.0;
            let ymag = scale * (height / longest) / 2.0;
            let znear = data.num("clip_start")?;
            let zfar = data.num("clip_end")?;
            json!({
                "type": "orthographic",
                "orthographic": {
                    "xmag": xmag as f64,
                    "ymag": ymag as f64,
                    "znear": znear as f64,
                    "zfar": zfar as f64,
                },
            })
        }
        other => {
            doc.warnings.push(format!(
                "camera '{name}': glTF has no {other} camera; skipped"
            ));
            return Ok(None);
        }
    };
    camera["name"] = json!(name);
    Ok(Some(camera))
}

/// `yfov_blender_to_gltf`: Blender's field of view spans the sensor's fitted axis, glTF's
/// `yfov` is always vertical.
fn vertical_fov(angle: f32, width: f32, height: f32, sensor_fit: &str) -> f32 {
    let aspect = width / height;
    if width >= height {
        if sensor_fit == "VERTICAL" {
            angle
        } else {
            2.0 * ((angle * 0.5).tan() / aspect).atan()
        }
    } else if sensor_fit == "HORIZONTAL" {
        2.0 * ((angle * 0.5).tan() / aspect).atan()
    } else {
        angle
    }
}

/// The `KHR_lights_punctual` light of a light data block, or `None` for an area light.
fn light(doc: &mut Doc, data: &R) -> Result<Option<Value>> {
    let name = data.string("name")?;
    let kind = data.string("type")?;
    let light_type = match kind.as_str() {
        "POINT" => "point",
        "SUN" => "directional",
        "SPOT" => "spot",
        other => {
            doc.warnings.push(format!(
                "light '{name}': glTF has no {other} light; skipped"
            ));
            return Ok(None);
        }
    };

    let color = color(data)?;
    let mut light = json!({
        "name": name,
        "type": light_type,
        "color": [color[0] as f64, color[1] as f64, color[2] as f64],
        "intensity": intensity(data, &kind)? as f64,
    });

    if kind == "SPOT" {
        let outer = data.num("spot_size")? * 0.5;
        let inner = outer - outer * data.num("spot_blend")?;
        light["spot"] = json!({
            "innerConeAngle": inner as f64,
            "outerConeAngle": outer as f64,
        });
    }
    if data.boolean("use_custom_distance")? {
        light["range"] = json!(data.num("cutoff_distance")? as f64);
    }
    Ok(Some(light))
}

/// The light's RGB colour, including its blackbody temperature when enabled.
fn color(data: &R) -> Result<[f32; 3]> {
    let base = data.array("color")?;
    if base.len() < 3 {
        return Err(format!(
            "light colour has {} components, expected 3",
            base.len()
        ));
    }
    let mut color = [base[0], base[1], base[2]];
    if data.boolean("use_temperature")? {
        let temperature = data.array("temperature_color")?;
        if temperature.len() < 3 {
            return Err(format!(
                "light temperature colour has {} components, expected 3",
                temperature.len()
            ));
        }
        for (channel, tint) in color.iter_mut().zip(&temperature[..3]) {
            *channel *= tint;
        }
    }
    Ok(color)
}

/// Radiant power in glTF's photometric units: lux for the sun, candela for point and spot.
fn intensity(data: &R, kind: &str) -> Result<f32> {
    let mut power = data.num("energy")?;
    if !data.boolean("normalize")? {
        power *= area(data, kind)?;
    }
    let luminous = if kind == "SUN" {
        power
    } else {
        // Blender gives a point or spot light's total power; glTF wants it per steradian.
        power / SPHERE
    };
    let exposure = (2.0f32).powf(data.num("exposure")?);
    Ok(luminous * WATTS_TO_LUMENS * exposure)
}

/// `BKE_light_area` for the light types glTF supports; the normalize option divides the
/// intensity by this area.
fn area(data: &R, kind: &str) -> Result<f32> {
    Ok(if kind == "SUN" {
        let half = data.num("sun_angle")? * 0.5;
        if half > 0.0 {
            PI * half.sin().powi(2)
        } else {
            1.0
        }
    } else {
        let radius = data.num("radius")?;
        if radius > 0.0 {
            SPHERE * radius * radius
        } else {
            4.0
        }
    })
}

/// Appends the `KHR_lights_punctual` light and returns its index.
fn push_light(doc: &mut Doc, light: Value) -> Result<usize> {
    const EXT: &str = "KHR_lights_punctual";
    doc.extension(EXT);
    let lights = &mut doc.root["extensions"][EXT]["lights"];
    if lights.is_null() {
        *lights = json!([]);
        doc.push("extensionsRequired", json!(EXT));
    }
    let lights = doc.root["extensions"][EXT]["lights"]
        .as_array_mut()
        .unwrap();
    lights.push(light);
    Ok(lights.len() - 1)
}
