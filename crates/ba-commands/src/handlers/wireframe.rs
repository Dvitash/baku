//! The `wireframe` preview preset: Workbench clay with every edge drawn by Freestyle (crease angle
//! 180°, black lines, hidden lines removed). Freestyle's Parameter Editor runs natively
//! (ba-freestyle), so no Python is involved.
//!
//! [`WireframeOverride`] changes the scene for one render and puts it back exactly on drop: the
//! shading fields it writes, `render.use_freestyle`, each view layer's `use_freestyle` and
//! Freestyle settings, the `show_render` of the scene's own line sets, and the line set and line
//! style it adds, which it removes again. With a GPU renderer the render handler runs in the
//! renderer process, so these writes happen on its replica and the author's scene never changes.

use super::asset::rna::{Arg, R};
use ba_protocol::{CommandError, ErrorCode};

const NAME: &str = "ba_wireframe";

/// A property written for the render and the value it had before.
struct Saved {
    owner: R,
    key: &'static str,
    value: Value,
}

enum Value {
    Str(String),
    Bool(bool),
    Num(f32),
    Array(Vec<f32>),
}

/// One view layer's line set and line style added for the render.
struct Added {
    linesets: R,
    lineset: R,
    linestyle: Option<R>,
}

pub(crate) struct WireframeOverride {
    saved: Vec<Saved>,
    added: Vec<Added>,
}

fn failed(e: String) -> CommandError {
    CommandError::new(ErrorCode::InternalError, format!("preset wireframe: {e}"))
        .with_hint("Use preset workbench, or render with preset scene.")
}

impl WireframeOverride {
    pub(crate) fn apply() -> Result<Self, CommandError> {
        let mut guard = Self {
            saved: Vec::new(),
            added: Vec::new(),
        };
        // On failure the guard drops here and puts back whatever it already changed.
        guard.setup().map_err(failed)?;
        Ok(guard)
    }

    fn setup(&mut self) -> Result<(), String> {
        let scene = R::context()?.ptr("scene")?;
        let shading = scene.ptr("display")?.ptr("shading")?;
        self.str(shading, "type", "SOLID")?;
        self.str(shading, "light", "STUDIO")?;
        self.str(shading, "color_type", "SINGLE")?;
        self.array(shading, "single_color", &[0.8, 0.8, 0.8])?;
        self.bool(shading, "show_xray", false)?;
        self.bool(shading, "show_shadows", false)?;
        self.bool(shading, "show_cavity", false)?;
        self.bool(shading, "show_object_outline", true)?;
        self.array(shading, "object_outline_color", &[0.0, 0.0, 0.0])?;
        self.bool(scene.ptr("render")?, "use_freestyle", true)?;

        let linestyles = R::data()?.ptr("linestyles")?;
        for layer in scene.ptr("view_layers")?.items()? {
            if !layer.boolean("use")? {
                continue;
            }
            self.bool(layer, "use_freestyle", true)?;
            let settings = layer.ptr("freestyle_settings")?;
            self.str(settings, "mode", "EDITOR")?;
            self.num(settings, "crease_angle", std::f32::consts::PI)?;
            self.bool(settings, "use_culling", false)?;
            self.bool(settings, "as_render_pass", false)?;
            let linesets = settings.ptr("linesets")?;
            for lineset in linesets.items()? {
                self.bool(lineset, "show_render", false)?;
            }
            self.num(linesets, "active_index", 0.0)?;
            let existing = linestyles
                .items()?
                .into_iter()
                .map(|style| style.string("name"))
                .collect::<Result<Vec<_>, _>>()?;
            let lineset = linesets.make("new", &[Arg::Str(NAME)])?;
            self.added.push(Added {
                linesets,
                lineset,
                linestyle: None,
            });
            // A new line set comes with a line style of its own: remove that one (never one the
            // scene had) and draw with ours, which the drop removes.
            if let Some(own) = lineset.opt("linestyle")?
                && !existing.contains(&own.string("name")?)
            {
                linestyles.exec("remove", &[Arg::Ptr(own)])?;
            }
            for (key, value) in [
                ("show_render", true),
                ("select_by_visibility", true),
                ("select_by_edge_types", true),
                ("select_by_face_marks", false),
                ("select_by_collection", false),
                ("select_by_image_border", false),
                ("select_silhouette", true),
                ("select_border", true),
                ("select_crease", true),
            ] {
                lineset.set_bool(key, value)?;
            }
            lineset.set_str("visibility", "VISIBLE")?;
            let style = linestyles.make("new", &[Arg::Str(NAME)])?;
            self.added.last_mut().expect("just added").linestyle = Some(style);
            lineset.set_ptr("linestyle", Some(style))?;
            style.write("color", Arg::Array(&[0.0, 0.0, 0.0]))?;
            style.write("thickness", Arg::Num(1.0))?;
            style.write("alpha", Arg::Num(1.0))?;
        }
        Ok(())
    }

    fn str(&mut self, owner: R, key: &'static str, value: &str) -> Result<(), String> {
        let old = owner.string(key)?;
        owner.set_str(key, value)?;
        self.saved.push(Saved {
            owner,
            key,
            value: Value::Str(old),
        });
        Ok(())
    }

    fn bool(&mut self, owner: R, key: &'static str, value: bool) -> Result<(), String> {
        let old = owner.boolean(key)?;
        owner.set_bool(key, value)?;
        self.saved.push(Saved {
            owner,
            key,
            value: Value::Bool(old),
        });
        Ok(())
    }

    fn num(&mut self, owner: R, key: &'static str, value: f32) -> Result<(), String> {
        let old = owner.num(key)?;
        owner.write(key, Arg::Num(value.into()))?;
        self.saved.push(Saved {
            owner,
            key,
            value: Value::Num(old),
        });
        Ok(())
    }

    fn array(&mut self, owner: R, key: &'static str, value: &[f32]) -> Result<(), String> {
        let old = owner.array(key)?;
        owner.write(key, Arg::Array(value))?;
        self.saved.push(Saved {
            owner,
            key,
            value: Value::Array(old),
        });
        Ok(())
    }
}

impl Drop for WireframeOverride {
    fn drop(&mut self) {
        let linestyles = R::data().and_then(|data| data.ptr("linestyles"));
        for added in self.added.drain(..).rev() {
            let _ = added.linesets.exec("remove", &[Arg::Ptr(added.lineset)]);
            if let (Some(style), Ok(linestyles)) = (added.linestyle, &linestyles) {
                let _ = linestyles.exec("remove", &[Arg::Ptr(style)]);
            }
        }
        // In reverse, so a field written twice ends at its first value.
        for saved in self.saved.drain(..).rev() {
            let _ = match &saved.value {
                Value::Str(v) => saved.owner.set_str(saved.key, v),
                Value::Bool(v) => saved.owner.set_bool(saved.key, *v),
                Value::Num(v) => saved.owner.write(saved.key, Arg::Num((*v).into())),
                Value::Array(v) => saved.owner.write(saved.key, Arg::Array(v)),
            };
        }
    }
}
