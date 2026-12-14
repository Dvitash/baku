//! Native `import_curve.svg`: the Rust port of Blender 5.3's `io_curve_svg` add-on
//! (`import_svg.py`, `svg_colors.py`, `svg_util.py`), creating Curve datablocks through the
//! same RNA calls the add-on makes so the result is stock Blender's.
//!
//! The document is parsed into a small DOM, every geometry node is read once (styles, splines,
//! transforms, `<defs>` references), and then the geometry tree is instantiated exactly the way
//! `SVGGeometry.createGeom` walks it: the same object and data names, collection, curve
//! dimensions and fill mode, spline types and cyclic flags, point coordinates, handles and
//! handle types, and the same SVG materials (a Diffuse BSDF node tree, sRGB-linearized color).
//!
//! Unlike stock, the file is read and parsed completely before the scene is touched: a cancelled
//! or rejected document leaves no collection behind. The input is bounded (64 MiB file, 256 DOM
//! levels, 250k elements, 64 nested `<use>` references, 50k instances, 2M points), and an error
//! while creating geometry rolls back every datablock the import made.

mod colors;
mod geometry;
mod parser;
pub mod util;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use glam::{Mat4, Vec3};
use serde_json::Value;

use crate::handlers::asset::scene::Handles;
use crate::handlers::asset::scene::rna::{Arg, R};
use blender_sys::BlenderEngine;
use geometry::{PathParser, Spline, SvgPoint};
use parser::Dom;
use util::{parse_array_of_floats, parse_coord, read_float, srgb_to_linearrgb};

type Result<T> = std::result::Result<T, String>;

/// The most bytes an SVG document may occupy. The document is read into memory and parsed into
/// a DOM before anything else happens, so the size is checked before reading rather than after.
const MAX_SVG_BYTES: u64 = 64 * 1024 * 1024;

/// The deepest `<use>` reference chain. A `<use>` may reference a container that contains more
/// `<use>` elements; cycles are skipped, but a deep chain would otherwise recurse natively.
const MAX_USE_DEPTH: usize = 64;

/// The deepest geometry instantiation of any kind (containers and `<use>` references). The DOM
/// depth is capped at `parser::MAX_DEPTH`; this bound also covers chains built by `<use>`.
const MAX_CREATE_DEPTH: usize = 256;

/// The most geometry instances a document may create. Repeated `<use>` references form a DAG
/// whose expansion is exponential ("billion laughs"): this cap makes it fail fast instead of
/// exhausting memory.
const MAX_EXPANDED_INSTANCES: usize = 50_000;

/// The most curve points one import may create, across every instance of every path.
const MAX_TOTAL_POINTS: usize = 2_000_000;

/// What the operator reports: `FINISHED` after creating the geometry, or `CANCELLED` with the
/// warning stock prints when the file is not parseable XML.
pub enum Outcome {
    Finished,
    Cancelled(String),
}

/// A parsed fill colour, without any Blender handle: parsing the whole document (styles
/// included) happens before the scene is touched, and materials are created on demand while the
/// geometry is built.
#[derive(Clone)]
struct Fill {
    /// The material cache key `colors::parse_color` produces.
    key: String,
    /// The fill's sRGB bytes.
    rgb: (f64, f64, f64),
}

/// `SVGEmptyStyles`: no fill decision has been made yet.
#[derive(Clone, Copy)]
struct Style {
    use_fill: Option<bool>,
    /// An index into `Loader::fills`; `Style` stays `Copy` and carries no RNA handle.
    fill: Option<usize>,
}

impl Style {
    const EMPTY: Self = Self {
        use_fill: None,
        fill: None,
    };
}

/// `import_svg.SVGGeometry`'s parsed geometry, one per document element the importer knows.
enum Kind {
    Svg,
    Defs,
    Symbol,
    Group,
    Use,
    Path {
        splines: Vec<Spline>,
        style: Style,
    },
    Rect {
        rect: [String; 4],
        rx: Option<String>,
        ry: Option<String>,
        style: Style,
    },
    Ellipse {
        cx: String,
        cy: String,
        rx: String,
        ry: String,
        style: Style,
    },
    Line {
        x1: String,
        y1: String,
        x2: String,
        y2: String,
    },
    Poly {
        points: Vec<(f64, f64)>,
        style: Style,
        closed: bool,
    },
}

struct Geom {
    node: usize,
    kind: Kind,
    children: Vec<usize>,
}

/// The importer's shared state, `SVGLoader`'s `context` plus the parsed geometry arena.
struct Loader {
    dom: Dom,
    geoms: Vec<Geom>,
    defines: HashMap<String, usize>,
    rects: Vec<(f64, f64)>,
    rect: (f64, f64),
    matrix_stack: Vec<Mat4>,
    matrix: Mat4,
    /// Parsed fills, interned while the document is read (no RNA involved).
    fills: Vec<Fill>,
    /// The materials created for those fills, by cache key; empty until geometry is created.
    materials: HashMap<String, R>,
    styles: Vec<Style>,
    style: Style,
    do_colormanage: bool,
    /// The target collection, linked only after the whole document has parsed.
    collection: Option<R>,
    unit_scale_length: f64,
    /// Bounds on the recursive geometry walk: its depth, open `<use>` chains, instantiated
    /// nodes and created points.
    depth: usize,
    use_depth: usize,
    instances: usize,
    point_total: usize,
}

/// Reads an SVG document within the byte budget. The size is checked before reading, and the
/// read itself is capped so a file that grows after the check cannot exceed the budget either.
fn read_document(path: &Path) -> Result<String> {
    let file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let length = file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?
        .len();
    if length > MAX_SVG_BYTES {
        return Err(format!(
            "'{}' is {length} bytes, above the {MAX_SVG_BYTES} byte SVG import budget",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(length as usize + 1);
    file.take(MAX_SVG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_SVG_BYTES {
        return Err(format!(
            "'{}' grew beyond the {MAX_SVG_BYTES} byte SVG import budget while it was read",
            path.display()
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| format!("{}: the file is not valid UTF-8: {error}", path.display()))
}

/// `import_svg.load`: imports one SVG file into the active scene.
pub fn load(engine: &BlenderEngine, path: &Path) -> Result<Outcome> {
    // Read, bound and parse the document completely before the scene is touched: a cancelled or
    // rejected file must leave the scene exactly as it was (stock leaves the linked collection
    // behind, which this port deliberately does not reproduce).
    let text = read_document(path)?;
    let dom = match parser::parse_document(&text) {
        Ok(dom) => dom,
        Err(error) => {
            return Ok(Outcome::Cancelled(format!(
                "Unable to parse XML, {error} for file '{}'",
                path.display()
            )));
        }
    };

    let mut matrix = Mat4::IDENTITY;
    let scale = 1.0 / 90.0 * 0.3048 / 12.0;
    matrix *= axis_scale(scale, 0);
    matrix *= axis_scale(-scale, 1);

    let mut loader = Loader {
        dom,
        geoms: Vec::new(),
        defines: HashMap::new(),
        rects: vec![(0.0, 0.0)],
        rect: (0.0, 0.0),
        matrix_stack: Vec::new(),
        matrix,
        fills: Vec::new(),
        materials: HashMap::new(),
        styles: vec![Style::EMPTY],
        style: Style::EMPTY,
        do_colormanage: true,
        collection: None,
        unit_scale_length: 1.0,
        depth: 0,
        use_depth: 0,
        instances: 0,
        point_total: 0,
    };
    let root = loader.dom.root;
    let geom = loader.new_geom(root, Kind::Svg);
    loader.parse_container(geom)?;

    let _handles = Handles::acquire()?;
    let scene = R::context()?.ptr("scene")?;
    let do_colormanage = scene
        .ptr("display_settings")
        .and_then(|settings| settings.string("display_device"))
        .map(|device| device != "NONE")
        .unwrap_or(true);
    let unit_scale_length = scene
        .ptr("unit_settings")
        .and_then(|units| units.num("scale_length"))
        .map(f64::from)
        .unwrap_or(1.0);

    // From here on the scene changes: the guard restores the object mode and removes every
    // datablock created by this import unless the geometry is built successfully.
    let guard = SceneGuard::capture(engine)?;
    // `load_svg` leaves any edit mode before creating objects.
    guard.leave_edit_mode()?;

    let svg_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let result = (|| -> Result<()> {
        let collection = R::data()?
            .ptr("collections")?
            .make("new", &[Arg::Str(&svg_name)])?;
        scene
            .ptr("collection")?
            .ptr("children")?
            .exec("link", &[Arg::Ptr(collection)])?;
        loader.collection = Some(collection);
        loader.do_colormanage = do_colormanage;
        loader.unit_scale_length = unit_scale_length;
        // Stock creates a fill's material while it parses the styles, so `bpy.data.materials`
        // holds one material per distinct fill even when no curve ends up using it (defs,
        // zero-sized shapes). Parsing here is scene-free, so the same materials are created now,
        // in first-use order, before any geometry.
        for index in 0..loader.fills.len() {
            loader.material(index)?;
        }
        let mut active = Vec::new();
        loader.create_geom(geom, false, &mut active)
    })();
    result?;
    guard.commit();
    Ok(Outcome::Finished)
}

/// The datablocks that existed before an import and the active object's mode. Dropping it
/// without `commit` removes everything the import created (objects before their curve data,
/// materials after the objects that use them) and restores the mode, so a failure part way
/// through leaves the scene as it was.
struct SceneGuard<'a> {
    engine: &'a BlenderEngine,
    before: Vec<(R, HashSet<u64>)>,
    mode: Option<String>,
    committed: bool,
}

impl<'a> SceneGuard<'a> {
    fn capture(engine: &'a BlenderEngine) -> Result<Self> {
        let data = R::data()?;
        let mut before = Vec::new();
        for kind in ["objects", "curves", "materials", "collections"] {
            let collection = data.ptr(kind)?;
            let ids = collection
                .items()?
                .into_iter()
                .map(|item| item.0.to_bits())
                .collect();
            before.push((collection, ids));
        }
        let mode = R::context()?
            .ptr("view_layer")?
            .ptr("objects")?
            .opt("active")?
            .map(|object| object.string("mode"))
            .transpose()?;
        Ok(Self {
            engine,
            before,
            mode,
            committed: false,
        })
    }

    /// `load_svg` leaves edit mode before creating objects; the previous mode is restored if the
    /// import fails afterwards.
    fn leave_edit_mode(&self) -> Result<()> {
        if self.mode.as_deref().is_none_or(|mode| mode == "OBJECT") {
            return Ok(());
        }
        if !self.engine.op_poll("object.mode_set").unwrap_or(false) {
            return Ok(());
        }
        let out = self
            .engine
            .op_call_json("object.mode_set", "{\"mode\":\"OBJECT\"}", None)
            .map_err(|error| error.message)?;
        check_operator_result(&out, "object.mode_set")
    }

    fn commit(mut self) {
        self.committed = true;
    }

    /// Remove everything created since the capture and restore the mode, reporting what could
    /// not be undone. Marking the guard finished keeps `Drop` from retrying silently.
    fn rollback(mut self) -> Result<()> {
        self.committed = true;
        self.rollback_parts()
    }

    fn rollback_parts(&self) -> Result<()> {
        let mut errors: Vec<String> = Vec::new();
        if let Some(mode) = self.mode.as_deref()
            && mode != "OBJECT"
            && self.engine.op_poll("object.mode_set").unwrap_or(false)
        {
            let args = format!("{{\"mode\":\"{mode}\"}}");
            match self.engine.op_call_json("object.mode_set", &args, None) {
                Ok(out) => {
                    if let Err(error) = check_operator_result(&out, "object.mode_set") {
                        errors.push(format!("could not restore {mode} mode: {error}"));
                    }
                }
                Err(error) => {
                    errors.push(format!("could not restore {mode} mode: {}", error.message))
                }
            }
        }
        for (collection, before) in &self.before {
            let items = match collection.items() {
                Ok(items) => items,
                Err(error) => {
                    errors.push(format!("could not list created data blocks: {error}"));
                    continue;
                }
            };
            for item in items {
                if before.contains(&item.0.to_bits()) {
                    continue;
                }
                if let Err(error) = collection.exec("remove", &[Arg::Ptr(item), Arg::Bool(true)]) {
                    errors.push(format!("could not remove a created data block: {error}"));
                }
            }
        }
        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.pop().unwrap()),
            _ => Err(errors.join("; ")),
        }
    }
}

impl Drop for SceneGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        let _ = self.rollback_parts();
    }
}

/// Checks an operator call's `{"ok": ...}` result, as the other native operator ports do.
fn check_operator_result(out: &str, op: &str) -> Result<()> {
    let result: Value = serde_json::from_str(out)
        .map_err(|error| format!("{op}: invalid operator result: {error}"))?;
    if result["ok"] != true {
        return Err(format!("{op} failed: {out}"));
    }
    Ok(())
}

/// `mathutils.Matrix.Scale(factor, 4, axis)` for a single axis. The stock add-on scales along
/// an axis, and mathutils builds that matrix as `1 + (factor - 1) * axis[i] * axis[j]` in
/// single precision: the subtraction loses digits, so a scale of 0.0002822 is stored as
/// 0.000282228. Reproducing the arithmetic keeps every coordinate the add-on makes.
fn axis_scale(factor: f64, axis: usize) -> Mat4 {
    let factor = factor as f32;
    let scaled = 1.0f32 + (factor - 1.0f32) * 1.0f32;
    let mut m = Mat4::IDENTITY.to_cols_array();
    m[axis * 5] = scaled;
    Mat4::from_cols_array(&m)
}

fn translation(x: f64, y: f64) -> Mat4 {
    Mat4::from_translation(Vec3::new(x as f32, y as f32, 0.0))
}

impl Loader {
    /// A new geometry for `node`, registered in `defines` by its id and class, as
    /// `SVGGeometry.__init__` does before its `parse`.
    fn new_geom(&mut self, node: usize, kind: Kind) -> usize {
        let index = self.geoms.len();
        if let Some(id) = self.dom.nodes[node].attr("id")
            && !id.is_empty()
        {
            self.defines.entry(format!("#{id}")).or_insert(index);
        }
        if let Some(class) = self.dom.nodes[node].attr("class")
            && !class.is_empty()
        {
            self.defines.entry(class.to_owned()).or_insert(index);
        }
        self.geoms.push(Geom {
            node,
            kind,
            children: Vec::new(),
        });
        index
    }

    /// `parseAbstractNode`: a child element's geometry, or none for elements the importer skips
    /// (text, metadata, ...).
    fn parse_abstract(&mut self, node: usize) -> Result<Option<usize>> {
        let name = self.dom.nodes[node].name.clone();
        let name = name.strip_prefix("svg:").unwrap_or(name.as_str());
        match name {
            "svg" => {
                let index = self.new_geom(node, Kind::Svg);
                self.parse_container(index)?;
                Ok(Some(index))
            }
            "defs" => {
                let index = self.new_geom(node, Kind::Defs);
                self.parse_container(index)?;
                Ok(Some(index))
            }
            "symbol" => {
                let index = self.new_geom(node, Kind::Symbol);
                self.parse_container(index)?;
                Ok(Some(index))
            }
            "g" => {
                let index = self.new_geom(node, Kind::Group);
                self.parse_container(index)?;
                Ok(Some(index))
            }
            "use" => Ok(Some(self.new_geom(node, Kind::Use))),
            "path" => {
                let style = self.parse_styles(node);
                let d = self.dom.nodes[node].attr("d").unwrap_or("").to_owned();
                let splines = PathParser::new(&d, style.use_fill.unwrap_or(false))?.parse()?;
                Ok(Some(self.new_geom(node, Kind::Path { splines, style })))
            }
            "rect" => {
                let mut rect = [String::new(), String::new(), String::new(), String::new()];
                for (slot, attr) in rect.iter_mut().zip(["x", "y", "width", "height"]) {
                    *slot = self.attr_or(node, attr, "0").to_owned();
                }
                let rx = self.dom.nodes[node].attr("rx").map(str::to_owned);
                let ry = self.dom.nodes[node].attr("ry").map(str::to_owned);
                let style = self.parse_styles(node);
                Ok(Some(self.new_geom(
                    node,
                    Kind::Rect {
                        rect,
                        rx,
                        ry,
                        style,
                    },
                )))
            }
            "ellipse" => {
                let cx = self.attr_or(node, "cx", "0").to_owned();
                let cy = self.attr_or(node, "cy", "0").to_owned();
                let rx = self.attr_or(node, "rx", "0").to_owned();
                let ry = self.attr_or(node, "ry", "0").to_owned();
                let style = self.parse_styles(node);
                Ok(Some(self.new_geom(
                    node,
                    Kind::Ellipse {
                        cx,
                        cy,
                        rx,
                        ry,
                        style,
                    },
                )))
            }
            "circle" => {
                let cx = self.attr_or(node, "cx", "0").to_owned();
                let cy = self.attr_or(node, "cy", "0").to_owned();
                let r = self.attr_or(node, "r", "0").to_owned();
                let style = self.parse_styles(node);
                Ok(Some(self.new_geom(
                    node,
                    Kind::Ellipse {
                        cx,
                        cy,
                        rx: r.clone(),
                        ry: r,
                        style,
                    },
                )))
            }
            "line" => {
                let x1 = self.attr_or(node, "x1", "0").to_owned();
                let y1 = self.attr_or(node, "y1", "0").to_owned();
                let x2 = self.attr_or(node, "x2", "0").to_owned();
                let y2 = self.attr_or(node, "y2", "0").to_owned();
                Ok(Some(self.new_geom(node, Kind::Line { x1, y1, x2, y2 })))
            }
            "polyline" | "polygon" => {
                let style = self.parse_styles(node);
                let values =
                    parse_array_of_floats(self.dom.nodes[node].attr("points").unwrap_or(""));
                let mut points = Vec::new();
                let mut previous = None;
                for value in values {
                    if !value.is_finite() {
                        return Err(format!("SVG {name} has a non-finite point coordinate"));
                    }
                    match previous.take() {
                        None => previous = Some(value),
                        Some(x) => points.push((x, value)),
                    }
                }
                Ok(Some(self.new_geom(
                    node,
                    Kind::Poly {
                        points,
                        style,
                        closed: name == "polygon",
                    },
                )))
            }
            _ => Ok(None),
        }
    }

    fn attr_or<'a>(&'a self, node: usize, attr: &str, default: &'a str) -> &'a str {
        match self.dom.nodes[node].attr(attr) {
            Some(value) if !value.is_empty() => value,
            _ => default,
        }
    }

    /// `SVGGeometryContainer.parse`: the node's own style is the style its children inherit.
    fn parse_container(&mut self, index: usize) -> Result<()> {
        let node = self.geoms[index].node;
        let style = self.parse_styles(node);
        self.styles.push(style);
        self.style = style;
        let children = self.dom.nodes[node].children.clone();
        let mut parsed = Vec::new();
        for child in children {
            if let Some(geom) = self.parse_abstract(child)? {
                parsed.push(geom);
            }
        }
        self.styles.pop();
        self.style = *self.styles.last().unwrap_or(&Style::EMPTY);
        self.geoms[index].children = parsed;
        Ok(())
    }

    /// `SVGParseStyles`: a style attribute wins outright, else the fill attribute, else the
    /// inherited style, else black.
    fn parse_styles(&mut self, node: usize) -> Style {
        let mut styles = Style::EMPTY;
        if let Some(style) = self.dom.nodes[node].attr("style").map(str::to_owned)
            && !style.is_empty()
        {
            for elem in style.split(';') {
                let fields: Vec<&str> = elem.split(':').collect();
                if fields.len() != 2 {
                    continue;
                }
                let name = fields[0].trim().to_lowercase();
                let value = fields[1].trim();
                if name == "fill" {
                    let value = value.to_lowercase();
                    if value == "none" {
                        styles.use_fill = Some(false);
                    } else {
                        styles.use_fill = Some(true);
                        styles.fill = self.fill(&value);
                    }
                }
            }
            if styles.use_fill.is_none() {
                styles.use_fill = Some(true);
                styles.fill = self.fill("#000");
            }
            return styles;
        }

        if styles.use_fill.is_none()
            && let Some(fill) = self.dom.nodes[node].attr("fill")
            && !fill.is_empty()
        {
            let fill = fill.to_lowercase();
            if fill == "none" {
                styles.use_fill = Some(false);
            } else {
                styles.use_fill = Some(true);
                styles.fill = self.fill(&fill);
            }
        }

        if styles.use_fill.is_none() && self.style.use_fill.is_some() {
            styles = self.style;
        }

        if styles.use_fill.is_none() {
            styles.use_fill = Some(true);
            styles.fill = self.fill("#000");
        }
        styles
    }

    /// `SVGGetMaterial`'s colour recognition: interns the fill so the style carries no handle.
    /// A spelling stock does not understand stays unresolved (`None`), as its material is.
    fn fill(&mut self, color: &str) -> Option<usize> {
        let (key, rgb) = colors::parse_color(color)?;
        if let Some(index) = self.fills.iter().position(|fill| fill.key == key) {
            return Some(index);
        }
        self.fills.push(Fill { key, rgb });
        Some(self.fills.len() - 1)
    }

    /// `SVGGetMaterial`: the cached material for a parsed fill, created on first use.
    fn material(&mut self, fill: usize) -> Result<R> {
        let Fill { key, rgb } = self.fills[fill].clone();
        let mut diffuse = [rgb.0 / 255.0, rgb.1 / 255.0, rgb.2 / 255.0];
        if self.do_colormanage {
            for channel in &mut diffuse {
                *channel = srgb_to_linearrgb(*channel);
            }
        }
        if let Some(material) = self.materials.get(&key) {
            return Ok(*material);
        }
        let material = R::data()?
            .ptr("materials")?
            .make("new", &[Arg::Str("SVGMat")])?;
        let tree = material.ptr("node_tree")?;
        let nodes = tree.ptr("nodes")?;
        nodes.exec("clear", &[])?;
        let bsdf = nodes.make("new", &[Arg::Str("ShaderNodeBsdfDiffuse")])?;
        let output = nodes.make("new", &[Arg::Str("ShaderNodeOutputMaterial")])?;
        let width = f64::from(bsdf.num("width")?);
        output.write("location", Arg::Array(&[(width + 20.0) as f32, 0.0]))?;
        let bsdf_out = bsdf
            .ptr("outputs")?
            .named("BSDF")?
            .ok_or("the Diffuse BSDF has no BSDF output")?;
        let surface = output
            .ptr("inputs")?
            .named("Surface")?
            .ok_or("the Material Output has no Surface input")?;
        tree.ptr("links")?
            .make("new", &[Arg::Ptr(bsdf_out), Arg::Ptr(surface)])?;
        let socket = bsdf
            .ptr("inputs")?
            .named("Color")?
            .ok_or("the Diffuse BSDF has no Color input")?;
        socket.write(
            "default_value",
            Arg::Array(&[diffuse[0] as f32, diffuse[1] as f32, diffuse[2] as f32, 0.0]),
        )?;
        material.write(
            "diffuse_color",
            Arg::Array(&[diffuse[0] as f32, diffuse[1] as f32, diffuse[2] as f32, 1.0]),
        )?;
        self.materials.insert(key, material);
        Ok(material)
    }

    // ----- transforms -------------------------------------------------------------------

    /// `SVGRectFromNode`.
    fn rect_from_node(&self, node: usize) -> Result<(f64, f64)> {
        let mut w = self.rect.0;
        let mut h = self.rect.1;
        if let Some(view_box) = self.dom.nodes[node].attr("viewBox")
            && !view_box.is_empty()
        {
            let fields = view_box_fields(view_box)?;
            w = parse_coord(&fields[2], w)?;
            h = parse_coord(&fields[3], h)?;
        } else {
            if let Some(width) = self.dom.nodes[node].attr("width")
                && !width.is_empty()
            {
                w = parse_coord(width, w)?;
            }
            if let Some(height) = self.dom.nodes[node].attr("height")
                && !height.is_empty()
            {
                h = parse_coord(height, h)?;
            }
        }
        Ok((w, h))
    }

    /// `SVGMatrixFromNode`.
    fn matrix_from_node(&self, node: usize) -> Result<Mat4> {
        let name = self.dom.nodes[node].name.as_str();
        let name = name.strip_prefix("svg:").unwrap_or(name);
        if !matches!(name, "svg" | "use" | "symbol") {
            return Ok(Mat4::IDENTITY);
        }
        let rect = self.rect;
        let has_user_coordinate = self.rects.len() > 1;
        let x = parse_coord(self.attr_or(node, "x", "0"), rect.0)?;
        let y = parse_coord(self.attr_or(node, "y", "0"), rect.1)?;
        let mut w = match self.dom.nodes[node].attr("width") {
            Some(value) if !value.is_empty() => parse_coord(value, rect.0)?,
            _ => rect.0,
        };
        let mut h = match self.dom.nodes[node].attr("height") {
            Some(value) if !value.is_empty() => parse_coord(value, rect.1)?,
            _ => rect.1,
        };
        let mut m = translation(x, y);
        if has_user_coordinate && rect.0 != 0.0 && rect.1 != 0.0 {
            m *= axis_scale(w / rect.0, 0);
            m *= axis_scale(h / rect.1, 1);
        }
        if let Some(view_box) = self.dom.nodes[node].attr("viewBox")
            && !view_box.is_empty()
        {
            let fields = view_box_fields(view_box)?;
            let vx = parse_coord(&fields[0], w)?;
            let vy = parse_coord(&fields[1], h)?;
            let vw = parse_coord(&fields[2], w)?;
            let vh = parse_coord(&fields[3], h)?;
            if vw == 0.0 || vh == 0.0 {
                return Ok(m);
            }
            let scale = if has_user_coordinate || (w != 0.0 && h != 0.0) {
                (w / vw).min(h / vh)
            } else {
                w = vw;
                h = vh;
                1.0
            };
            let tx = (w - vw * scale) / 2.0;
            let ty = (h - vh * scale) / 2.0;
            m *= translation(tx, ty);
            m *= translation(-vx, -vy);
            m *= axis_scale(scale, 0);
            m *= axis_scale(scale, 1);
        }
        Ok(m)
    }

    /// `SVGParseTransform`: the transform attribute as a matrix, or none when it has none.
    fn transform_from_node(&self, node: usize) -> Result<Option<Mat4>> {
        let Some(transform) = self.dom.nodes[node].attr("transform") else {
            return Ok(None);
        };
        if transform.is_empty() {
            return Ok(None);
        }
        parse_transform(transform).map(Some)
    }

    fn transform_point(&self, point: (f64, f64)) -> [f32; 3] {
        let v = self
            .matrix
            .transform_point3(Vec3::new(point.0 as f32, point.1 as f32, 0.0));
        [v.x, v.y, v.z]
    }

    fn push_matrix(&mut self, matrix: Mat4) {
        self.matrix_stack.push(self.matrix);
        self.matrix *= matrix;
    }

    fn pop_matrix(&mut self) {
        self.matrix = self.matrix_stack.pop().unwrap_or(Mat4::IDENTITY);
    }

    fn push_rect(&mut self, rect: (f64, f64)) {
        self.rects.push(rect);
        self.rect = rect;
    }

    fn pop_rect(&mut self) {
        self.rects.pop();
        self.rect = *self.rects.last().unwrap_or(&(0.0, 0.0));
    }

    // ----- creation ----------------------------------------------------------------------

    fn create_geom(
        &mut self,
        index: usize,
        instancing: bool,
        active: &mut Vec<usize>,
    ) -> Result<()> {
        if self.instances >= MAX_EXPANDED_INSTANCES {
            return Err(format!(
                "SVG import expands to more than the {MAX_EXPANDED_INSTANCES} instance limit"
            ));
        }
        self.instances += 1;
        if active.contains(&index) {
            return Ok(());
        }
        if self.depth >= MAX_CREATE_DEPTH {
            return Err(format!(
                "SVG geometry nests deeper than the {MAX_CREATE_DEPTH} level limit"
            ));
        }
        self.depth += 1;
        active.push(index);
        let result = (|| {
            let node = self.geoms[index].node;
            let matrix = self.transform_from_node(node)?;
            if let Some(matrix) = matrix {
                self.push_matrix(matrix);
            }
            let result = self.do_create_geom(index, instancing, active);
            if matrix.is_some() {
                self.pop_matrix();
            }
            result
        })();
        active.pop();
        self.depth -= 1;
        result
    }

    fn create_children(
        &mut self,
        index: usize,
        instancing: bool,
        active: &mut Vec<usize>,
    ) -> Result<()> {
        let children = self.geoms[index].children.clone();
        for child in children {
            self.create_geom(child, instancing, active)?;
        }
        Ok(())
    }

    fn do_create_geom(
        &mut self,
        index: usize,
        instancing: bool,
        active: &mut Vec<usize>,
    ) -> Result<()> {
        let node = self.geoms[index].node;
        match &self.geoms[index].kind {
            Kind::Svg => self.create_svg(index, active),
            Kind::Defs => Ok(()),
            Kind::Symbol => {
                if !instancing {
                    return Ok(());
                }
                let matrix = self.matrix_from_node(node)?;
                self.push_matrix(matrix);
                let result = self.create_children(index, false, active);
                self.pop_matrix();
                result
            }
            Kind::Group => self.create_children(index, instancing, active),
            Kind::Use => {
                let reference = self.dom.nodes[node]
                    .attr("xlink:href")
                    .unwrap_or("")
                    .to_owned();
                let Some(&geom) = self.defines.get(&reference) else {
                    return Ok(());
                };
                if self.use_depth >= MAX_USE_DEPTH {
                    return Err(format!(
                        "SVG <use> references nest deeper than the {MAX_USE_DEPTH} level limit"
                    ));
                }
                let rect = self.rect_from_node(node)?;
                self.use_depth += 1;
                self.push_rect(rect);
                let matrix = self.matrix_from_node(node)?;
                self.push_matrix(matrix);
                let result = self.create_geom(geom, true, active);
                self.pop_matrix();
                self.pop_rect();
                self.use_depth -= 1;
                result
            }
            Kind::Path { .. } => self.create_path(index),
            Kind::Rect { .. } => self.create_rect(index),
            Kind::Ellipse { .. } => self.create_ellipse(index),
            Kind::Line { .. } => self.create_line(index),
            Kind::Poly { .. } => self.create_poly(index),
        }
    }

    fn create_svg(&mut self, index: usize, active: &mut Vec<usize>) -> Result<()> {
        let node = self.geoms[index].node;
        let rect = self.rect_from_node(node)?;
        let mut matrix = self.matrix_from_node(node)?;

        let mut unit = "";
        if let Some(height) = self.dom.nodes[node].attr("height")
            && !height.is_empty()
        {
            let (_, last_char) = read_float(height, 0)?;
            unit = height.get(last_char..).unwrap_or("").trim();
        }
        let has_view_box = self.dom.nodes[node]
            .attr("viewBox")
            .is_some_and(|value| !value.is_empty());
        let viewbox = if has_view_box {
            parse_array_of_floats(self.dom.nodes[node].attr("viewBox").unwrap_or(""))
        } else {
            Vec::new()
        };
        if viewbox.len() == 4 && matches!(unit, "cm" | "mm" | "in" | "pt" | "pc") {
            // Convert the document's units to Blender units.
            let mut unitscale = util::units(unit).unwrap_or(1.0) / 90.0 * 1000.0 / 39.3701;
            unitscale /= self.unit_scale_length;
            matrix *= axis_scale(unitscale, 0);
            matrix *= axis_scale(unitscale, 1);
        }
        if has_view_box {
            if viewbox.len() < 4 {
                return Err("Invalid viewBox".into());
            }
            matrix *= translation(0.0, -viewbox[1] - viewbox[3]);
        }
        self.push_matrix(matrix);
        self.push_rect(rect);
        let result = self.create_children(index, false, active);
        self.pop_rect();
        self.pop_matrix();
        result
    }

    fn new_curve(&mut self, node: usize) -> Result<R> {
        let Some(collection) = self.collection else {
            return Err("SVG geometry was created before its collection was linked".into());
        };
        let curve = R::data()?
            .ptr("curves")?
            .make("new", &[Arg::Str("Curve"), Arg::Str("CURVE")])?;
        let object = R::data()?
            .ptr("objects")?
            .make("new", &[Arg::Str("Curve"), Arg::Ptr(curve)])?;
        collection
            .ptr("objects")?
            .exec("link", &[Arg::Ptr(object)])?;
        if let Some(id) = self.dom.nodes[node].attr("id")
            && !id.is_empty()
        {
            object.write("name", Arg::Str(id))?;
            curve.write("name", Arg::Str(id))?;
        }
        Ok(object)
    }

    /// The stock importer's curve presentation: filled outlines are 2D curves using BOTH fill
    /// mode with their SVG material, everything else is a 3D curve.
    fn apply_style(&mut self, curve: R, style: &Style) -> Result<()> {
        if style.use_fill == Some(true) {
            curve.write("dimensions", Arg::Str("2D"))?;
            curve.write("fill_mode", Arg::Str("BOTH"))?;
            // An unresolved fill spelling still adds a slot, empty: bpy's append(None).
            let arg = match style.fill {
                Some(fill) => Arg::Ptr(self.material(fill)?),
                None => Arg::Null,
            };
            curve.ptr("materials")?.exec("append", &[arg])?;
        } else {
            curve.write("dimensions", Arg::Str("3D"))?;
        }
        Ok(())
    }

    /// Adds one bezier spline to `curve` the way the stock importer does: coordinates and
    /// explicit handles first, then the handle types, so Blender derives a VECTOR point's
    /// handles from its neighbours exactly as it does for the add-on.
    ///
    /// Also enforces the import's cumulative point budget (paths are capped per document while
    /// parsing; repeated `<use>` references multiply their points) and rejects non-finite
    /// coordinates a transform could have produced.
    fn write_spline(&mut self, curve: R, points: &[SvgPoint], closed: bool) -> Result<()> {
        if points.is_empty() {
            return Ok(());
        }
        self.point_total = self.point_total.saturating_add(points.len());
        if self.point_total > MAX_TOTAL_POINTS {
            return Err(format!(
                "SVG import would create more than the {MAX_TOTAL_POINTS} point limit"
            ));
        }
        for point in points {
            let finite = |value: f64| value.is_finite();
            if !finite(point.x)
                || !finite(point.y)
                || point
                    .handle_left
                    .is_some_and(|handle| !finite(handle.0) || !finite(handle.1))
                || point
                    .handle_right
                    .is_some_and(|handle| !finite(handle.0) || !finite(handle.1))
            {
                return Err("SVG geometry has a non-finite coordinate".into());
            }
        }
        let spline = curve.ptr("splines")?.make("new", &[Arg::Str("BEZIER")])?;
        spline.write("use_cyclic_u", Arg::Bool(closed))?;
        let bezier = spline.ptr("bezier_points")?;
        if points.len() > 1 {
            bezier.exec("add", &[Arg::Num((points.len() - 1) as f64)])?;
        }
        let mut co = Vec::with_capacity(points.len() * 3);
        let mut handle_left = Vec::with_capacity(points.len() * 3);
        let mut handle_right = Vec::with_capacity(points.len() * 3);
        let mut left_types = Vec::with_capacity(points.len());
        let mut right_types = Vec::with_capacity(points.len());
        for point in points {
            co.extend_from_slice(&[point.x as f32, point.y as f32, 0.0]);
            let left = point.handle_left.unwrap_or((0.0, 0.0));
            handle_left.extend_from_slice(&[left.0 as f32, left.1 as f32, 0.0]);
            let right = point.handle_right.unwrap_or((0.0, 0.0));
            handle_right.extend_from_slice(&[right.0 as f32, right.1 as f32, 0.0]);
            left_types.push(handle_type_value(point.handle_left_type));
            right_types.push(handle_type_value(point.handle_right_type));
        }
        // One write per attribute: 45k points in blender_icons.svg would otherwise be four
        // property writes each. Handle types are RNA enums, written as their values (FREE 0,
        // VECTOR 2); handle positions are ignored for a VECTOR point, as in bpy.
        bezier.put("co", &mut co)?;
        bezier.put("handle_left", &mut handle_left)?;
        bezier.put("handle_right", &mut handle_right)?;
        bezier.put_ints("handle_left_type", &mut left_types)?;
        bezier.put_ints("handle_right_type", &mut right_types)?;
        // A bulk enum write does not flag the spline's handles for recalculation, and a VECTOR
        // point's handles are only derived when it does (bpy's own behaviour). Re-setting the
        // first point's type, even to the same value, recalculates the whole spline exactly as
        // the add-on's per-point assignments leave it.
        if points
            .iter()
            .any(|point| point.handle_left_type == "VECTOR" || point.handle_right_type == "VECTOR")
        {
            let first = bezier.at(0)?;
            first.write("handle_left_type", Arg::Str(points[0].handle_left_type))?;
            first.write("handle_right_type", Arg::Str(points[0].handle_right_type))?;
        }
        Ok(())
    }

    fn create_path(&mut self, index: usize) -> Result<()> {
        let node = self.geoms[index].node;
        let Kind::Path { splines, style } = &self.geoms[index].kind else {
            unreachable!()
        };
        let splines = splines.clone();
        let style = *style;
        let object = self.new_curve(node)?;
        let curve = object.ptr("data")?;
        self.apply_style(curve, &style)?;
        for spline in splines {
            let mut spline = spline;
            spline.fix_up_closing_handles();
            let points: Vec<SvgPoint> = spline
                .points
                .iter()
                .map(|point| {
                    let co = self.transform_point((point.x, point.y));
                    SvgPoint {
                        x: f64::from(co[0]),
                        y: f64::from(co[1]),
                        handle_left: point
                            .handle_left
                            .map(|handle| self.transform_point(handle))
                            .map(|handle| (f64::from(handle[0]), f64::from(handle[1]))),
                        handle_left_type: point.handle_left_type,
                        handle_right: point
                            .handle_right
                            .map(|handle| self.transform_point(handle))
                            .map(|handle| (f64::from(handle[0]), f64::from(handle[1]))),
                        handle_right_type: point.handle_right_type,
                    }
                })
                .collect();
            self.write_spline(curve, &points, spline.closed)?;
        }
        Ok(())
    }

    fn create_rect(&mut self, index: usize) -> Result<()> {
        let node = self.geoms[index].node;
        let Kind::Rect {
            rect,
            rx,
            ry,
            style,
        } = &self.geoms[index].kind
        else {
            unreachable!()
        };
        let rect = rect.clone();
        let rx = rx.clone();
        let ry = ry.clone();
        let style = *style;

        let crect = self.rect;
        let mut parsed = [0.0; 4];
        for (i, value) in parsed.iter_mut().enumerate() {
            *value = parse_coord(&rect[i], if i % 2 == 0 { crect.0 } else { crect.1 })?;
        }
        let mut rx_value = 0.0;
        let mut ry_value = 0.0;
        let has_rx = rx.as_deref().is_some_and(|value| !value.is_empty());
        let has_ry = ry.as_deref().is_some_and(|value| !value.is_empty());
        if has_rx && has_ry {
            rx_value = parse_coord(rx.as_deref().unwrap(), parsed[0])?.min(parsed[2] / 2.0);
            ry_value = parse_coord(ry.as_deref().unwrap(), parsed[1])?.min(parsed[3] / 2.0);
        } else if has_rx {
            rx_value = parse_coord(rx.as_deref().unwrap(), parsed[0])?.min(parsed[2] / 2.0);
            ry_value = rx_value.min(parsed[3] / 2.0);
            rx_value = ry_value;
        } else if has_ry {
            ry_value = parse_coord(ry.as_deref().unwrap(), parsed[1])?.min(parsed[3] / 2.0);
            rx_value = ry_value.min(parsed[2] / 2.0);
            ry_value = rx_value;
        }

        let object = self.new_curve(node)?;
        let curve = object.ptr("data")?;
        self.apply_style(curve, &style)?;

        let (corners, rounded) = geometry::rect_corners(
            parsed[0], parsed[1], parsed[2], parsed[3], rx_value, ry_value,
        );
        let mut points = Vec::with_capacity(corners.len());
        for corner in corners {
            let co = self.transform_point((corner.0, corner.1));
            let mut point = SvgPoint {
                x: f64::from(co[0]),
                y: f64::from(co[1]),
                handle_left: None,
                handle_left_type: "VECTOR",
                handle_right: None,
                handle_right_type: "VECTOR",
            };
            if rounded {
                if let Some(handle) = corner.2 {
                    let handle = self.transform_point(handle);
                    point.handle_right_type = "FREE";
                    point.handle_right = Some((f64::from(handle[0]), f64::from(handle[1])));
                } else {
                    point.handle_left_type = "FREE";
                    point.handle_left = Some((f64::from(co[0]), f64::from(co[1])));
                }
            }
            points.push(point);
        }
        self.write_spline(curve, &points, true)
    }

    fn create_ellipse(&mut self, index: usize) -> Result<()> {
        let node = self.geoms[index].node;
        let Kind::Ellipse {
            cx,
            cy,
            rx,
            ry,
            style,
        } = &self.geoms[index].kind
        else {
            unreachable!()
        };
        let cx = cx.clone();
        let cy = cy.clone();
        let rx = rx.clone();
        let ry = ry.clone();
        let style = *style;

        let crect = self.rect;
        let cx = parse_coord(&cx, crect.0)?;
        let cy = parse_coord(&cy, crect.1)?;
        let rx = parse_coord(&rx, crect.0)?;
        let ry = parse_coord(&ry, crect.1)?;
        if rx == 0.0 || ry == 0.0 {
            // Automatic handles would not work in this case, so stock creates nothing.
            return Ok(());
        }

        let object = self.new_curve(node)?;
        let curve = object.ptr("data")?;
        self.apply_style(curve, &style)?;

        let coords = geometry::ellipse_points(cx, cy, rx, ry);
        let mut points = Vec::with_capacity(4);
        for [co, handle_left, handle_right] in coords {
            let co = self.transform_point(co);
            let handle_left = self.transform_point(handle_left);
            let handle_right = self.transform_point(handle_right);
            points.push(SvgPoint {
                x: f64::from(co[0]),
                y: f64::from(co[1]),
                handle_left: Some((f64::from(handle_left[0]), f64::from(handle_left[1]))),
                handle_left_type: "FREE",
                handle_right: Some((f64::from(handle_right[0]), f64::from(handle_right[1]))),
                handle_right_type: "FREE",
            });
        }
        self.write_spline(curve, &points, true)
    }

    fn create_line(&mut self, index: usize) -> Result<()> {
        let node = self.geoms[index].node;
        let Kind::Line { x1, y1, x2, y2 } = &self.geoms[index].kind else {
            unreachable!()
        };
        let (x1, y1, x2, y2) = (x1.clone(), y1.clone(), x2.clone(), y2.clone());
        let crect = self.rect;
        let x1 = parse_coord(&x1, crect.0)?;
        let y1 = parse_coord(&y1, crect.1)?;
        let x2 = parse_coord(&x2, crect.0)?;
        let y2 = parse_coord(&y2, crect.1)?;

        let object = self.new_curve(node)?;
        let curve = object.ptr("data")?;
        // The stock line geometry never applies a style: it stays a 3D curve.
        let mut points = Vec::with_capacity(2);
        for point in [(x1, y1), (x2, y2)] {
            let co = self.transform_point(point);
            points.push(SvgPoint {
                x: f64::from(co[0]),
                y: f64::from(co[1]),
                handle_left: None,
                handle_left_type: "VECTOR",
                handle_right: None,
                handle_right_type: "VECTOR",
            });
        }
        // Stock marks a line's spline cyclic, even though it is open.
        self.write_spline(curve, &points, true)
    }

    fn create_poly(&mut self, index: usize) -> Result<()> {
        let node = self.geoms[index].node;
        let Kind::Poly {
            points,
            style,
            closed,
        } = &self.geoms[index].kind
        else {
            unreachable!()
        };
        let points = points.clone();
        let style = *style;
        let closed = *closed;

        let object = self.new_curve(node)?;
        let curve = object.ptr("data")?;
        if closed && style.use_fill == Some(true) {
            curve.write("dimensions", Arg::Str("2D"))?;
            curve.write("fill_mode", Arg::Str("BOTH"))?;
            let arg = match style.fill {
                Some(fill) => Arg::Ptr(self.material(fill)?),
                None => Arg::Null,
            };
            curve.ptr("materials")?.exec("append", &[arg])?;
        } else {
            curve.write("dimensions", Arg::Str("3D"))?;
        }

        let mut out = Vec::with_capacity(points.len());
        for point in points {
            let co = self.transform_point(point);
            out.push(SvgPoint {
                x: f64::from(co[0]),
                y: f64::from(co[1]),
                handle_left: None,
                handle_left_type: "VECTOR",
                handle_right: None,
                handle_right_type: "VECTOR",
            });
        }
        self.write_spline(curve, &out, closed)
    }
}

/// The RNA enum value of a handle type the importer uses: FREE is 0, VECTOR is 2.
fn handle_type_value(handle_type: &str) -> i32 {
    match handle_type {
        "VECTOR" => 2,
        _ => 0,
    }
}

fn view_box_fields(view_box: &str) -> Result<Vec<String>> {
    let fields: Vec<String> = view_box
        .replace(',', " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if fields.len() < 4 {
        return Err(format!("Invalid viewBox '{view_box}'"));
    }
    Ok(fields)
}

/// `SVGParseTransform`: every `<func>(<params>)` in the attribute, multiplied in written order.
fn parse_transform(transform: &str) -> Result<Mat4> {
    let bytes = transform.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut matrix = Mat4::IDENTITY;
    while i < n {
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_begin = i;
        while i < n && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
        }
        if i == name_begin {
            i += 1;
            continue;
        }
        let name = &transform[name_begin..i];
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n || bytes[i] != b'(' {
            i += 1;
            continue;
        }
        i += 1;
        let content_begin = i;
        while i < n && bytes[i] != b')' {
            i += 1;
        }
        if i >= n {
            return Err("Unknown transform function: unterminated".into());
        }
        let content = &transform[content_begin..i];
        i += 1;
        let params: Vec<String> = content
            .replace(',', " ")
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        matrix *= transform_function(name, &params)?;
    }
    Ok(matrix)
}

fn number(params: &[String], index: usize) -> Result<f64> {
    let token = params
        .get(index)
        .ok_or_else(|| "transform function needs more parameters".to_owned())?;
    let value = token
        .parse::<f64>()
        .map_err(|_| format!("Invalid transform parameter '{token}'"))?;
    if !value.is_finite() {
        return Err(format!("Non-finite transform parameter '{token}'"));
    }
    Ok(value)
}

fn transform_function(name: &str, params: &[String]) -> Result<Mat4> {
    Ok(match name {
        "translate" => {
            let tx = number(params, 0)?;
            let ty = if params.len() > 1 {
                number(params, 1)?
            } else {
                0.0
            };
            translation(tx, ty)
        }
        "scale" => {
            let sx = number(params, 0)?;
            let sy = if params.len() > 1 {
                number(params, 1)?
            } else {
                sx
            };
            axis_scale(sx, 0) * axis_scale(sy, 1)
        }
        "skewY" => {
            let ang = number(params, 0)? * std::f64::consts::PI / 180.0;
            Mat4::from_cols_array(&[
                1.0,
                ang.tan() as f32,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
            ])
        }
        "skewX" => {
            let ang = number(params, 0)? * std::f64::consts::PI / 180.0;
            Mat4::from_cols_array(&[
                1.0,
                0.0,
                0.0,
                0.0,
                ang.tan() as f32,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
            ])
        }
        "matrix" => {
            let a = number(params, 0)?;
            let b = number(params, 1)?;
            let c = number(params, 2)?;
            let d = number(params, 3)?;
            let e = number(params, 4)?;
            let f = number(params, 5)?;
            Mat4::from_cols_array(&[
                a as f32, b as f32, 0.0, 0.0, c as f32, d as f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
                e as f32, f as f32, 0.0, 1.0,
            ])
        }
        "rotate" => {
            let ang = number(params, 0)? * std::f64::consts::PI / 180.0;
            let (cx, cy) = if params.len() >= 3 {
                (number(params, 1)?, number(params, 2)?)
            } else {
                (0.0, 0.0)
            };
            let tm = translation(cx, cy);
            let (sin, cos) = ang.sin_cos();
            let rm = Mat4::from_cols_array(&[
                cos as f32,
                sin as f32,
                0.0,
                0.0,
                -sin as f32,
                cos as f32,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
            ]);
            tm * rm * tm.inverse()
        }
        _ => return Err(format!("Unknown transform function: {name}")),
    })
}

/// Joins an ImportHelper `files[].name` onto its `directory`. A name that is absolute or that
/// contains `..` would let a caller read outside the selected directory, so it is rejected
/// rather than joined.
fn checked_join(directory: &str, name: &str) -> Result<PathBuf> {
    if name.is_empty() {
        return Err("the file name is empty".into());
    }
    let relative = Path::new(name);
    if relative.is_absolute() {
        return Err("absolute paths are not allowed in files[].name".into());
    }
    for component in relative.components() {
        match component {
            Component::ParentDir => {
                return Err("'..' components are not allowed in files[].name".into());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("absolute paths are not allowed in files[].name".into());
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    let joined = Path::new(directory).join(relative);
    // The lexical check is not containment: a symlink inside the selected directory can resolve
    // anywhere. Compare the resolved target with the resolved selected directory.
    let base = if directory.is_empty() {
        std::env::current_dir()
            .map_err(|error| format!("cannot resolve the current directory: {error}"))?
    } else {
        PathBuf::from(directory)
    };
    let base = std::fs::canonicalize(&base)
        .map_err(|error| format!("cannot resolve '{}': {error}", base.display()))?;
    let resolved = std::fs::canonicalize(&joined)
        .map_err(|error| format!("cannot resolve '{}': {error}", joined.display()))?;
    if !resolved.starts_with(&base) {
        return Err(format!(
            "the file '{}' resolves outside the selected directory",
            name
        ));
    }
    Ok(resolved)
}

/// The operator body: imports one file, or every file the operator lists.
pub fn import_operator(engine: &BlenderEngine, options: &Value) -> Result<Outcome> {
    let files = options.get("files").and_then(Value::as_array);
    if let Some(files) = files.filter(|files| !files.is_empty()) {
        // ImportHelper's directory defaults to the empty string, joined onto each name.
        let directory = options
            .get("directory")
            .and_then(Value::as_str)
            .unwrap_or("");
        // The batch is one transaction: if any file fails, every object and material the batch
        // already created is removed again, so "3 of 4 files did not import" never leaves a
        // partial batch in the scene.
        let batch = SceneGuard::capture(engine)?;
        let mut diagnostics = Vec::new();
        let mut finished = 0usize;
        for (index, file) in files.iter().enumerate() {
            let Some(name) = file.get("name").and_then(Value::as_str) else {
                diagnostics.push(format!("item {}: no file name", index + 1));
                continue;
            };
            let path = match checked_join(directory, name) {
                Ok(path) => path,
                Err(error) => {
                    diagnostics.push(format!("item {} ('{name}'): {error}", index + 1));
                    continue;
                }
            };
            match load(engine, &path) {
                Ok(Outcome::Finished) => finished += 1,
                Ok(Outcome::Cancelled(message)) => diagnostics.push(if message.is_empty() {
                    format!("'{}': cancelled", path.display())
                } else {
                    message
                }),
                Err(error) => diagnostics.push(format!("'{}': {error}", path.display())),
            }
        }
        if !diagnostics.is_empty() {
            // Any failed or cancelled item fails the operator, with one line per item so a
            // batch never reports success while silently dropping files. Earlier items are
            // rolled back, and a cleanup failure is reported instead of swallowed.
            let cleanup = batch.rollback();
            let mut message = format!(
                "{} of {} SVG files did not import",
                diagnostics.len(),
                files.len()
            );
            for diagnostic in diagnostics {
                message.push_str("\n- ");
                message.push_str(&diagnostic);
            }
            if let Err(error) = cleanup {
                message.push_str("\n- rollback: ");
                message.push_str(&error);
            }
            return Ok(Outcome::Cancelled(message));
        }
        batch.commit();
        debug_assert_eq!(finished, files.len());
        return Ok(Outcome::Finished);
    }
    let path = options
        .get("filepath")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "import_curve.svg needs a filepath".to_owned())?;
    load(engine, Path::new(path))
}
