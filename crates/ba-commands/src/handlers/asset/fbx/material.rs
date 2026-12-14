//! FBX materials, textures and videos, matching Blender's `PrincipledBSDFWrapper`
//! -> `FbxSurfacePhong` mapping so `ufbx` (`UFBX_SHADER_BLENDER_PHONG`) and
//! Blender's native `wm.fbx_import` round-trip PBR properties accurately.

use ufbx_write::{Material, MaterialType, PropType, Texture, Vec3, Video};

use super::super::scene::{
    Result,
    rna::R,
    shader::{
        self, color_of, find_texture, input, normal_of, read_mapping, scalar_of, surface_shaders,
    },
};
use super::FbxCtx;

pub(super) fn write(ctx: &mut FbxCtx<'_>, mat: R) -> Result<Material> {
    let name = mat.string("name")?;
    if let Some(&existing) = ctx.materials.get(&name) {
        return Ok(existing);
    }

    let fbx_mat = ctx.fbx.create_material(MaterialType::FbxPhong, &name);
    ctx.materials.insert(name.clone(), fbx_mat);

    let tree = mat.opt("node_tree")?;
    let (principled, emission) = match tree {
        Some(t) => surface_shaders(t),
        None => (None, None),
    };

    let fallback_diffuse = mat
        .array("diffuse_color")
        .ok()
        .filter(|c| c.len() >= 3)
        .map(|c| [c[0], c[1], c[2]])
        .unwrap_or([0.8, 0.8, 0.8]);

    let sock_color = |s: R| color_of(s).or_else(|| shader::default_color(s));
    let sock_scalar = |s: R| scalar_of(s).or_else(|| s.num("default_value").ok());

    let base_color = principled
        .and_then(|p| input(p, "Base Color").or_else(|| input(p, "BaseColor")))
        .and_then(sock_color)
        .unwrap_or(if emission.is_some() && principled.is_none() {
            [0.0, 0.0, 0.0]
        } else {
            fallback_diffuse
        });

    let metallic = principled
        .and_then(|p| input(p, "Metallic"))
        .and_then(sock_scalar)
        .unwrap_or_else(|| mat.num("metallic").unwrap_or(0.0));

    let roughness = principled
        .and_then(|p| input(p, "Roughness"))
        .and_then(sock_scalar)
        .unwrap_or_else(|| mat.num("roughness").unwrap_or(0.5));

    let specular_ior = principled
        .and_then(|p| input(p, "Specular IOR Level").or_else(|| input(p, "Specular")))
        .and_then(sock_scalar)
        .unwrap_or(0.5);

    let alpha = principled
        .and_then(|p| input(p, "Alpha"))
        .and_then(sock_scalar)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);

    let (em_color, em_strength) = if let Some(em) = emission {
        (
            input(em, "Color").and_then(sock_color).unwrap_or([0.0; 3]),
            input(em, "Strength").and_then(sock_scalar).unwrap_or(1.0),
        )
    } else if let Some(p) = principled {
        (
            input(p, "Emission Color")
                .or_else(|| input(p, "Emission"))
                .and_then(sock_color)
                .unwrap_or([0.0; 3]),
            input(p, "Emission Strength")
                .and_then(sock_scalar)
                .unwrap_or(0.0),
        )
    } else {
        ([0.0; 3], 0.0)
    };

    let (normal_tex, normal_strength, is_bump) = principled
        .and_then(|p| input(p, "Normal"))
        .map(normal_of)
        .unwrap_or((None, None, false));
    if is_bump {
        ctx.warnings.push(format!(
            "material '{name}': bump mapping is not exported as a normal texture"
        ));
    }
    let bump_factor = if normal_tex.is_some() {
        normal_strength.unwrap_or(1.0) as f64
    } else {
        0.0
    };

    let rgb = |c: [f32; 3]| Vec3 {
        x: c[0] as f64,
        y: c[1] as f64,
        z: c[2] as f64,
    };
    let diffuse_v = rgb(base_color);
    let transparent_color = if alpha < 1e-5 || alpha > 1.0 - 1e-5 {
        let inv = (1.0 - alpha) as f64;
        Vec3 {
            x: inv,
            y: inv,
            z: inv,
        }
    } else {
        diffuse_v
    };
    let s_tmp = (1.0 - roughness as f64) * 10.0;
    let shininess = s_tmp * s_tmp;

    ctx.fbx.set_vec3(fbx_mat.0, "DiffuseColor", diffuse_v)?;
    ctx.fbx.set_real(fbx_mat.0, "DiffuseFactor", 1.0)?;
    ctx.fbx
        .set_vec3(fbx_mat.0, "EmissiveColor", rgb(em_color))?;
    ctx.fbx
        .set_real(fbx_mat.0, "EmissiveFactor", em_strength as f64)?;
    ctx.fbx.set_vec3(
        fbx_mat.0,
        "AmbientColor",
        Vec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
    )?;
    ctx.fbx.set_real(fbx_mat.0, "AmbientFactor", 0.0)?;
    ctx.fbx
        .set_vec3(fbx_mat.0, "TransparentColor", transparent_color)?;
    ctx.fbx
        .set_real(fbx_mat.0, "TransparencyFactor", 1.0 - alpha as f64)?;
    ctx.fbx
        .add_real(fbx_mat.0, "Opacity", PropType::Number, alpha as f64)?;
    ctx.fbx.set_real(fbx_mat.0, "BumpFactor", bump_factor)?;
    ctx.fbx.set_vec3(fbx_mat.0, "SpecularColor", diffuse_v)?;
    ctx.fbx
        .set_real(fbx_mat.0, "SpecularFactor", (specular_ior as f64) * 0.5)?;
    ctx.fbx
        .add_real(fbx_mat.0, "Shininess", PropType::Number, shininess)?;
    ctx.fbx
        .set_real(fbx_mat.0, "ShininessExponent", shininess)?;
    ctx.fbx.set_vec3(fbx_mat.0, "ReflectionColor", diffuse_v)?;
    ctx.fbx
        .set_real(fbx_mat.0, "ReflectionFactor", metallic as f64)?;

    if let Some(p) = principled {
        let slots: &[(&str, &str, &str, bool)] = &[
            ("Base Color", "base_color_texture", "DiffuseColor", false),
            ("Alpha", "alpha_texture", "TransparencyFactor", true),
            (
                "Emission Strength",
                "emission_strength_texture",
                "EmissiveFactor",
                true,
            ),
            (
                "Emission Color",
                "emission_color_texture",
                "EmissiveColor",
                false,
            ),
            (
                "Specular IOR Level",
                "specular_texture",
                "SpecularFactor",
                true,
            ),
            ("Roughness", "roughness_texture", "ShininessExponent", true),
            ("Metallic", "metallic_texture", "ReflectionFactor", true),
        ];
        for &(socket_name, tex_name, fbx_prop, is_data) in slots {
            if let Some(tex_node) = input(p, socket_name).and_then(find_texture)
                && let Some(tex) = write_texture(ctx, tex_node, tex_name, is_data)?
            {
                ctx.fbx.material_set_texture(fbx_mat, fbx_prop, tex);
            }
        }
        if let Some(tex_node) = normal_tex
            && let Some(tex) = write_texture(ctx, tex_node, "normalmap_texture", true)?
        {
            ctx.fbx.material_set_texture(fbx_mat, "NormalMap", tex);
        }
    } else if let Some(em) = emission
        && let Some(tex_node) = input(em, "Color").and_then(find_texture)
        && let Some(tex) = write_texture(ctx, tex_node, "emission_color_texture", false)?
    {
        ctx.fbx.material_set_texture(fbx_mat, "EmissiveColor", tex);
    }

    Ok(fbx_mat)
}

fn write_texture(
    ctx: &mut FbxCtx<'_>,
    node: R,
    tex_name: &str,
    is_data: bool,
) -> Result<Option<Texture>> {
    let Some(image) = node.opt("image")? else {
        return Ok(None);
    };
    let img_name = image.string("name")?;
    let source = image.string("source")?;
    if source == "TILED" {
        ctx.warnings.push(format!(
            "image '{img_name}' is a UDIM tile set; export its tiles as separate files first"
        ));
        return Ok(None);
    }

    let (video, portable) = get_or_create_video(ctx, &image, is_data)?;
    let tex = ctx.fbx.create_texture(tex_name);
    ctx.fbx.texture_set_video(tex, video);
    // Both fields carry the same portable path inside the export tree. An absolute host path in
    // `filename` made every moved export point at the machine that wrote it.
    ctx.fbx.texture_set_filename(tex, &portable);
    ctx.fbx.texture_set_relative_filename(tex, &portable);

    let wrap = match node.string("extension").unwrap_or_default().as_str() {
        "REPEAT" => 0,
        _ => 1,
    };
    ctx.fbx.set_int(tex.0, "WrapModeU", wrap)?;
    ctx.fbx.set_int(tex.0, "WrapModeV", wrap)?;
    ctx.fbx.set_bool(tex.0, "UseMaterial", true)?;
    ctx.fbx.set_bool(tex.0, "UseMipMap", false)?;

    let alpha_mode = image.string("alpha_mode").unwrap_or_default();
    let alpha_source = if alpha_mode == "NONE" { 0 } else { 2 };
    let _ = ctx
        .fbx
        .add_int(tex.0, "AlphaSource", PropType::Enum, alpha_source);
    ctx.fbx
        .set_bool(tex.0, "PremultiplyAlpha", alpha_mode == "STRAIGHT")?;

    if let Some(mapping) = read_mapping(&node)? {
        ctx.fbx.set_vec3(
            tex.0,
            "Translation",
            Vec3 {
                x: mapping.location[0] as f64,
                y: mapping.location[1] as f64,
                z: mapping.location[2] as f64,
            },
        )?;
        ctx.fbx.set_vec3(
            tex.0,
            "Rotation",
            Vec3 {
                x: -(mapping.rotation[0] as f64),
                y: -(mapping.rotation[1] as f64),
                z: -(mapping.rotation[2] as f64),
            },
        )?;
        let inv = |s: f32| if s.abs() > 1e-12 { 1.0 / s as f64 } else { 1.0 };
        ctx.fbx.set_vec3(
            tex.0,
            "Scaling",
            Vec3 {
                x: inv(mapping.scale[0]),
                y: inv(mapping.scale[1]),
                z: inv(mapping.scale[2]),
            },
        )?;
    }

    Ok(Some(tex))
}

/// A sidecar file the FBX refers to, staged during gather and published only once the whole
/// export has been gathered successfully.
pub(super) struct Sidecar {
    /// A file to copy, or `None` when `bytes` are written instead.
    pub source: Option<std::path::PathBuf>,
    pub bytes: Option<Vec<u8>>,
    /// Path relative to the export directory, with `/` separators.
    pub relative: String,
}

impl Sidecar {
    /// Write this sidecar into `export_dir`, through a temporary file so a failed write never
    /// leaves a truncated texture behind.
    pub(super) fn publish(&self, export_dir: &std::path::Path) -> Result<()> {
        let target = export_dir.join(self.relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create '{}': {error}", parent.display()))?;
        }
        if let Some(source) = &self.source {
            if std::fs::canonicalize(source).ok() == std::fs::canonicalize(&target).ok()
                && target.is_file()
            {
                return Ok(());
            }
            std::fs::copy(source, &target).map_err(|error| {
                format!("copy {} to {}: {error}", source.display(), target.display())
            })?;
            return Ok(());
        }
        let bytes = self.bytes.as_deref().unwrap_or_default();
        let temp = target.with_file_name(format!(
            ".{}.{}.tmp",
            target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "texture".into()),
            std::process::id()
        ));
        std::fs::write(&temp, bytes)
            .map_err(|error| format!("write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, &target).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("write {}: {error}", target.display())
        })
    }
}

/// A collision-free `textures/<stem>.<ext>` relative path.
///
/// Two images with the same datablock name, or one image used in two roles, previously wrote
/// the same sidecar: the second silently replaced the first.
fn reserve_texture_name(ctx: &mut FbxCtx<'_>, name: &str, extension: Option<&str>) -> String {
    let base = safe_image_name(name, extension);
    let (stem, extension) = match base.rsplit_once('.') {
        Some((stem, extension)) => (stem.to_owned(), extension.to_owned()),
        None => (base, "png".to_owned()),
    };
    let mut index = 1usize;
    loop {
        let candidate = if index == 1 {
            format!("textures/{stem}.{extension}")
        } else {
            format!("textures/{stem}_{index}.{extension}")
        };
        if ctx.used_texture_names.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

fn get_or_create_video(ctx: &mut FbxCtx<'_>, image: &R, is_data: bool) -> Result<(Video, String)> {
    let img_name = image.string("name")?;
    let filepath = image.string("filepath")?;
    let source = image.string("source")?;
    let packed = image.opt("packed_file")?.is_some();
    let dirty = image.boolean("is_dirty").unwrap_or(false);
    let from_file = source == "FILE" || source == "SEQUENCE";

    let disk_path = if from_file && !packed && !dirty {
        shader::resolved_image_disk_path(&filepath).filter(|p| p.is_file())
    } else {
        None
    };
    let canon_dir =
        std::fs::canonicalize(ctx.export_dir).unwrap_or_else(|_| ctx.export_dir.to_path_buf());

    // Identity of the bytes, independent of the portable name: the same image used by several
    // materials must reuse one video and one sidecar, not reserve `name_2.png` for each use.
    let source_key = match &disk_path {
        Some(disk) => format!(
            "file|{is_data}|{}",
            std::fs::canonicalize(disk)
                .unwrap_or_else(|_| disk.clone())
                .to_string_lossy()
        ),
        None => format!("bytes|{is_data}|{img_name}"),
    };
    if let Some((video, portable)) = ctx.videos.get(&source_key) {
        return Ok((*video, portable.clone()));
    }

    // One portable policy for both filename fields: a path inside the export tree keeps its
    // relative spelling, everything else is copied (or encoded) into `textures/` and referred
    // to by that relative name. No host path is ever serialized.
    let (portable, sidecar) = if let Some(ref disk) = disk_path {
        let abs = std::fs::canonicalize(disk).unwrap_or_else(|_| disk.clone());
        if let Ok(inside) = abs.strip_prefix(&canon_dir) {
            let relative = inside.to_string_lossy().replace('\\', "/");
            if !relative.starts_with("..") && !relative.is_empty() {
                (relative, None)
            } else {
                external_sidecar(ctx, &img_name, disk, &abs)?
            }
        } else {
            external_sidecar(ctx, &img_name, disk, &abs)?
        }
    } else {
        // Packed, generated, dirty or missing on disk: try to read the loaded pixels.
        // An unresolved external FILE image that has never loaded pixels (size 0x0, not packed,
        // not dirty) matches stock FBX by warning and keeping a portable relative filename without
        // embedding bytes; an image that *has* pixels or is packed/generated must encode cleanly.
        match shader::pixel_rgba(image, is_data) {
            Ok((width, height, rgba)) => {
                let png = shader::encode_png(width, height, &rgba)
                    .map_err(|error| format!("image '{img_name}': {error}"))?;
                let relative = reserve_texture_name(ctx, &img_name, Some("png"));
                (
                    relative.clone(),
                    Some(Sidecar {
                        source: None,
                        bytes: Some(png),
                        relative,
                    }),
                )
            }
            Err(error)
                if from_file
                    && !packed
                    && !image.boolean("is_dirty").unwrap_or(false)
                    && error.contains("has no size") =>
            {
                ctx.warnings.push(format!(
                    "FBX image '{img_name}' is missing on disk and has no loaded pixels; exporting portable reference only"
                ));
                let ext = filepath.rsplit('.').next().filter(|e| {
                    !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric())
                });
                (reserve_texture_name(ctx, &img_name, ext), None)
            }
            Err(error) => return Err(format!("image '{img_name}': {error}")),
        }
    };

    let video = ctx.fbx.create_video(&img_name);
    ctx.fbx.video_set_filename(video, &portable);
    ctx.fbx.video_set_relative_filename(video, &portable);
    if let Some(sidecar) = sidecar {
        if let Some(bytes) = &sidecar.bytes
            && (from_file || packed)
        {
            // Keep the encoded bytes in the FBX as well, as the stock exporter does for
            // packed images; the sidecar makes the file usable outside Blender too.
            ctx.fbx.video_set_content(video, bytes);
        }
        ctx.sidecars.push(sidecar);
    }

    ctx.videos.insert(source_key, (video, portable.clone()));
    Ok((video, portable))
}

/// Stage a copy of an external image under a collision-free name in `textures/`.
fn external_sidecar(
    ctx: &mut FbxCtx<'_>,
    img_name: &str,
    disk: &std::path::Path,
    abs: &std::path::Path,
) -> Result<(String, Option<Sidecar>)> {
    let extension = disk
        .extension()
        .and_then(|e| e.to_str())
        .or_else(|| sniff_extension(disk));
    let relative = reserve_texture_name(ctx, img_name, extension);
    Ok((
        relative.clone(),
        Some(Sidecar {
            source: Some(abs.to_path_buf()),
            bytes: None,
            relative,
        }),
    ))
}

/// A filesystem-safe image file name for the export tree, forced to a real extension.
fn safe_image_name(name: &str, extension: Option<&str>) -> String {
    let stem = sanitize_filename(name);
    let stem = match std::path::Path::new(&stem)
        .file_stem()
        .and_then(|s| s.to_str())
    {
        Some(stem) if !stem.is_empty() => stem.to_owned(),
        _ => "image".to_owned(),
    };
    let extension = extension
        .filter(|extension| !extension.is_empty())
        .unwrap_or("png");
    format!("{stem}.{extension}")
}

/// The extension matching an image's bytes, when the source file has none.
fn sniff_extension(path: &std::path::Path) -> Option<&'static str> {
    use std::io::Read;
    let mut head = [0u8; 8];
    let mut file = std::fs::File::open(path).ok()?;
    let read = file.read(&mut head).ok()?;
    let head = &head[..read];
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else {
        None
    }
}
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "image".into()
    } else {
        cleaned
    }
}
