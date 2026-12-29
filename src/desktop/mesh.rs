//! Solid geometry preview for produced models. No CAD scripts are executed.
use super::{design, theme};
use eframe::{
    egui,
    glow::{self, HasContext},
};
use glam::{Mat4, Vec3, Vec4};
use std::{
    collections::HashMap,
    io::{Cursor, Read},
    path::Path,
    sync::{Arc, Mutex, Weak},
    thread::ThreadId,
};

const MAX_3MF_XML_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TRIANGLES: usize = 2_000_000;
const MAX_GLTF_NODE_VISITS: usize = 64_000;
const MAX_GLTF_NODE_DEPTH: usize = 64;

pub struct Mesh {
    vertices: Vec<f32>, // position, normal, material color
    pub triangles: usize,
    pub extent: [f32; 3],
    min_z: f32,
    units: &'static str,
}

impl Mesh {
    fn triangle(&mut self, p: [Vec3; 3], color: [f32; 3]) -> Result<(), String> {
        if self.triangles >= MAX_TRIANGLES {
            return Err("This 3D model exceeds the 2,000,000-triangle preview limit.".into());
        }
        if p.iter().any(|p| !p.is_finite()) {
            return Err("The model contains non-finite coordinates.".into());
        }
        let n = (p[1] - p[0]).cross(p[2] - p[0]).normalize_or_zero();
        for point in p {
            self.vertices.extend_from_slice(&point.to_array());
            self.vertices.extend_from_slice(&n.to_array());
            self.vertices.extend_from_slice(&color);
        }
        self.triangles += 1;
        Ok(())
    }
    fn normalize(&mut self) -> Result<(), String> {
        if self.triangles == 0 {
            return Err("No triangle geometry was found in this model.".into());
        }
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        for v in self.vertices.chunks_exact(9) {
            let p = Vec3::new(v[0], v[1], v[2]);
            min = min.min(p);
            max = max.max(p);
        }
        let extent = max - min;
        self.extent = extent.to_array();
        let scale = 2.0_f32 / extent.max_element().max(1e-9_f32);
        let center = min + extent * 0.5_f32;
        self.min_z = (min.z - center.z) * scale;
        for v in self.vertices.chunks_exact_mut(9) {
            let p = (Vec3::new(v[0], v[1], v[2]) - center) * scale;
            v[..3].copy_from_slice(&p.to_array());
        }
        Ok(())
    }

    pub(crate) fn copy_summary(&self) -> String {
        format!(
            "Envelope: X {} × Y {} × Z {} {}\nTriangles: {}",
            format_dim(self.extent[0]),
            format_dim(self.extent[1]),
            format_dim(self.extent[2]),
            self.units,
            format_count(self.triangles),
        )
    }
}

fn parse_3mf_hex_color(value: &str) -> Option<[f32; 3]> {
    let hex = value.trim().strip_prefix('#')?;
    if !hex.is_ascii() || (hex.len() != 6 && hex.len() != 8) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([
        f32::from(r) / 255.0_f32,
        f32::from(g) / 255.0_f32,
        f32::from(b) / 255.0_f32,
    ])
}

fn parse_3mf_transform(value: &str) -> Result<Mat4, String> {
    let nums: Vec<f32> = value
        .split_ascii_whitespace()
        .map(|part| part.parse::<f32>().map_err(|_| "Invalid 3MF transform matrix.".to_owned()))
        .collect::<Result<_, _>>()?;
    if nums.len() != 12 || nums.iter().any(|v| !v.is_finite()) {
        return Err("Invalid 3MF 3×4 transform matrix.".into());
    }
    // 3MF row-vector affine transform: [x y z 1] * M
    Ok(Mat4::from_cols(
        Vec4::new(nums[0], nums[1], nums[2], 0.0_f32),
        Vec4::new(nums[3], nums[4], nums[5], 0.0_f32),
        Vec4::new(nums[6], nums[7], nums[8], 0.0_f32),
        Vec4::new(nums[9], nums[10], nums[11], 1.0_f32),
    ))
}

type ThreeMfTriangle<'a> = ([usize; 3], Option<(&'a str, usize)>);

struct ThreeMfObject<'a> {
    default_pid: Option<&'a str>,
    default_pindex: Option<usize>,
    vertices: Vec<Vec3>,
    triangles: Vec<ThreeMfTriangle<'a>>,
    components: Vec<(&'a str, Mat4)>,
}

fn emit_3mf_object(
    id: &str,
    transform: Mat4,
    objects: &HashMap<&str, ThreeMfObject<'_>>,
    materials: &HashMap<&str, Vec<[f32; 3]>>,
    solid: [f32; 3],
    mesh: &mut Mesh,
    depth: usize,
) -> Result<(), String> {
    if depth > 64 {
        return Err("The 3MF component hierarchy is too deep to preview.".into());
    }
    let Some(obj) = objects.get(id) else {
        return Ok(());
    };
    let resolve_color = |pid: Option<&str>, pindex: Option<usize>| -> [f32; 3] {
        pid.and_then(|key| materials.get(key))
            .and_then(|palette| palette.get(pindex.unwrap_or(0)).copied())
            .unwrap_or(solid)
    };
    let obj_color = resolve_color(obj.default_pid, obj.default_pindex);
    for &(ids, mat_override) in &obj.triangles {
        if mesh.triangles >= MAX_TRIANGLES {
            return Err("This 3MF model exceeds the 2,000,000-triangle preview limit.".into());
        }
        let mut p = [Vec3::ZERO; 3];
        for (slot, index) in ids.iter().enumerate() {
            let v = *obj
                .vertices
                .get(*index)
                .ok_or("Invalid 3MF vertex index.")?;
            p[slot] = transform.transform_point3(v);
        }
        let color = match mat_override {
            Some((pid, pindex)) => resolve_color(Some(pid), Some(pindex)),
            None => obj_color,
        };
        mesh.triangle(p, color)?;
    }
    for &(child_id, child_xform) in &obj.components {
        emit_3mf_object(
            child_id,
            transform * child_xform,
            objects,
            materials,
            solid,
            mesh,
            depth + 1,
        )?;
    }
    Ok(())
}

fn load_3mf(bytes: &[u8], mesh: &mut Mesh, solid: [f32; 3]) -> Result<(), String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("Invalid 3MF archive: {e}"))?;
    let model_idx = archive
        .index_for_name("3D/3dmodel.model")
        .or_else(|| {
            (0..archive.len()).find(|&i| {
                archive
                    .name_for_index(i)
                    .map(|n| n.trim_start_matches('/').eq_ignore_ascii_case("3d/3dmodel.model"))
                    .unwrap_or(false)
            })
        })
        .or_else(|| {
            (0..archive.len()).find(|&i| {
                archive
                    .name_for_index(i)
                    .map(|n| n.to_ascii_lowercase().ends_with(".model"))
                    .unwrap_or(false)
            })
        })
        .ok_or("No 3D/3dmodel.model part was found in this 3MF archive.")?;

    let mut entry = archive.by_index(model_idx).map_err(|e| e.to_string())?;
    if entry.size() > MAX_3MF_XML_BYTES {
        return Err("This 3MF model XML exceeds the 64 MiB preview limit.".into());
    }
    let mut raw = Vec::new();
    entry
        .by_ref()
        .take(MAX_3MF_XML_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() as u64 > MAX_3MF_XML_BYTES {
        return Err("This 3MF model XML exceeds the 64 MiB preview limit.".into());
    }
    let xml = std::str::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw))
        .map_err(|_| "Could not decode 3MF model XML as UTF-8.".to_owned())?;
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 500_000,
        },
    )
    .map_err(|e| format!("Invalid 3MF XML: {e}"))?;
    let root = doc.root_element();
    mesh.units = match root
        .attribute("unit")
        .map(|u| u.to_ascii_lowercase())
        .as_deref()
    {
        Some("micron") => "µm",
        Some("millimeter") | None => "mm",
        Some("centimeter") => "cm",
        Some("meter") => "m",
        Some("inch") => "in",
        Some("foot") => "ft",
        _ => "model units",
    };

    let mut materials: HashMap<&str, Vec<[f32; 3]>> = HashMap::new();
    let mut objects: HashMap<&str, ThreeMfObject<'_>> = HashMap::new();
    let mut object_order: Vec<&str> = Vec::new();

    for resources in root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "resources")
    {
        for child in resources.children().filter(|n| n.is_element()) {
            match child.tag_name().name() {
                "basematerials" => {
                    if let Some(id) = child.attribute("id") {
                        let colors = child
                            .children()
                            .filter(|n| n.is_element() && n.tag_name().name() == "base")
                            .map(|base| {
                                base.attribute("displaycolor")
                                    .and_then(parse_3mf_hex_color)
                                    .unwrap_or(solid)
                            })
                            .collect();
                        materials.insert(id, colors);
                    }
                }
                "colorgroup" => {
                    if let Some(id) = child.attribute("id") {
                        let colors = child
                            .children()
                            .filter(|n| n.is_element() && n.tag_name().name() == "color")
                            .map(|col| {
                                col.attribute("color")
                                    .and_then(parse_3mf_hex_color)
                                    .unwrap_or(solid)
                            })
                            .collect();
                        materials.insert(id, colors);
                    }
                }
                "object" => {
                    let Some(id) = child.attribute("id") else {
                        continue;
                    };
                    let default_pid = child.attribute("pid");
                    let default_pindex = child
                        .attribute("pindex")
                        .and_then(|v| v.parse::<usize>().ok());
                    let mut vertices = Vec::new();
                    let mut triangles = Vec::new();
                    let mut components = Vec::new();
                    for part in child.children().filter(|n| n.is_element()) {
                        match part.tag_name().name() {
                            "mesh" => {
                                for section in part.children().filter(|n| n.is_element()) {
                                    match section.tag_name().name() {
                                        "vertices" => {
                                            for v in section.children().filter(|n| {
                                                n.is_element() && n.tag_name().name() == "vertex"
                                            }) {
                                                let coord = |attr: &str| -> Result<f32, String> {
                                                    v.attribute(attr)
                                                        .ok_or_else(|| {
                                                            format!("Missing 3MF vertex {attr} coordinate.")
                                                        })?
                                                        .parse::<f32>()
                                                        .map_err(|_| {
                                                            format!("Invalid 3MF vertex {attr} coordinate.")
                                                        })
                                                };
                                                vertices.push(Vec3::new(
                                                    coord("x")?,
                                                    coord("y")?,
                                                    coord("z")?,
                                                ));
                                            }
                                        }
                                        "triangles" => {
                                            for t in section.children().filter(|n| {
                                                n.is_element() && n.tag_name().name() == "triangle"
                                            }) {
                                                let idx = |attr: &str| -> Result<usize, String> {
                                                    t.attribute(attr)
                                                        .ok_or_else(|| {
                                                            format!("Missing 3MF triangle {attr} index.")
                                                        })?
                                                        .parse::<usize>()
                                                        .map_err(|_| {
                                                            format!("Invalid 3MF triangle {attr} index.")
                                                        })
                                                };
                                                let pid = t.attribute("pid").or(default_pid);
                                                let p1 = t
                                                    .attribute("p1")
                                                    .and_then(|v| v.parse::<usize>().ok())
                                                    .or(default_pindex);
                                                let mat_override =
                                                    pid.and_then(|p| p1.map(|i| (p, i)));
                                                triangles.push((
                                                    [idx("v1")?, idx("v2")?, idx("v3")?],
                                                    mat_override,
                                                ));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            "components" => {
                                for comp in part.children().filter(|n| {
                                    n.is_element() && n.tag_name().name() == "component"
                                }) {
                                    if let Some(target) = comp.attribute("objectid") {
                                        let xform = match comp.attribute("transform") {
                                            Some(raw_xform) => parse_3mf_transform(raw_xform)?,
                                            None => Mat4::IDENTITY,
                                        };
                                        components.push((target, xform));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    object_order.push(id);
                    objects.insert(
                        id,
                        ThreeMfObject {
                            default_pid,
                            default_pindex,
                            vertices,
                            triangles,
                            components,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    let mut build_items: Vec<(&str, Mat4)> = Vec::new();
    for build in root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "build")
    {
        for item in build
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "item")
        {
            if let Some(id) = item.attribute("objectid") {
                let xform = match item.attribute("transform") {
                    Some(raw_xform) => parse_3mf_transform(raw_xform)?,
                    None => Mat4::IDENTITY,
                };
                build_items.push((id, xform));
            }
        }
    }

    if build_items.is_empty() {
        for id in object_order {
            emit_3mf_object(id, Mat4::IDENTITY, &objects, &materials, solid, mesh, 0)?;
        }
    } else {
        for (id, xform) in build_items {
            emit_3mf_object(id, xform, &objects, &materials, solid, mesh, 0)?;
        }
    }
    Ok(())
}

pub fn load(bytes: &[u8], extension: &str, path: Option<&Path>) -> Result<Arc<Mesh>, String> {
    let ext = extension.to_ascii_lowercase();
    let mut mesh = Mesh {
        vertices: Vec::new(),
        triangles: 0,
        extent: [0.0_f32; 3],
        min_z: -1.0_f32,
        units: if matches!(ext.as_str(), "glb" | "gltf") {
            "m"
        } else {
            "model units"
        },
    };
    let solid = [0.60_f32, 0.66_f32, 0.74_f32];
    match ext.as_str() {
        "stl" => {
            let stl = stl_io::read_stl(&mut Cursor::new(bytes)).map_err(|e| e.to_string())?;
            if stl.faces.len() > MAX_TRIANGLES {
                return Err("This STL model exceeds the 2,000,000-triangle preview limit.".into());
            }
            for f in stl.faces {
                let mut p = [Vec3::ZERO; 3];
                for (slot, idx) in f.vertices.iter().enumerate() {
                    let v = *stl
                        .vertices
                        .get(*idx)
                        .ok_or("Invalid STL vertex index.")?;
                    p[slot] = Vec3::from_array(v.into());
                }
                mesh.triangle(p, solid)?;
            }
        }
        "obj" => {
            let (objects, _) = tobj::load_obj_buf(
                &mut Cursor::new(bytes),
                &tobj::LoadOptions {
                    triangulate: true,
                    single_index: true,
                    ..Default::default()
                },
                |_| Ok((Vec::new(), Default::default())),
            )
            .map_err(|e| e.to_string())?;
            for object in objects {
                for f in object.mesh.indices.chunks_exact(3) {
                    if mesh.triangles >= MAX_TRIANGLES {
                        return Err(
                            "This OBJ model exceeds the 2,000,000-triangle preview limit.".into(),
                        );
                    }
                    let mut p = [Vec3::ZERO; 3];
                    for (n, i) in f.iter().enumerate() {
                        let start = (*i as usize)
                            .checked_mul(3)
                            .ok_or("Invalid OBJ vertex index")?;
                        let end = start.checked_add(3).ok_or("Invalid OBJ vertex index")?;
                        let v = object
                            .mesh
                            .positions
                            .get(start..end)
                            .ok_or("Invalid OBJ vertex index")?;
                        p[n] = Vec3::new(v[0], v[1], v[2]);
                    }
                    mesh.triangle(p, solid)?;
                }
            }
        }
        "3mf" => {
            load_3mf(bytes, &mut mesh, solid)?;
        }
        "glb" | "gltf" => {
            use base64::Engine;
            let gltf = gltf::Gltf::from_slice(bytes).map_err(|e| e.to_string())?;
            let mut buffers = Vec::new();
            for buffer in gltf.buffers() {
                let data = match buffer.source() {
                    gltf::buffer::Source::Bin => {
                        gltf.blob.clone().ok_or("Missing GLB binary buffer")?
                    }
                    gltf::buffer::Source::Uri(uri) if uri.starts_with("data:") => {
                        let (mime, body) =
                            uri.split_once(',').ok_or("Invalid embedded glTF buffer")?;
                        if !mime.ends_with(";base64") {
                            return Err("Only base64 glTF data buffers can be previewed.".into());
                        }
                        base64::engine::general_purpose::STANDARD
                            .decode(body)
                            .map_err(|e| e.to_string())?
                    }
                    gltf::buffer::Source::Uri(uri) => {
                        if uri.contains(':') || uri.contains('\0') || uri.contains('\\') {
                            return Err(
                                "Remote or unsafe glTF buffers are not loaded. Use a self-contained GLB."
                                    .into(),
                            );
                        }
                        let rel = Path::new(uri);
                        if rel.is_absolute()
                            || rel.as_os_str().is_empty()
                            || !rel
                                .components()
                                .all(|c| matches!(c, std::path::Component::Normal(_)))
                        {
                            return Err(
                                "glTF external buffers must use a clean relative path inside the model folder. Use a self-contained GLB."
                                    .into(),
                            );
                        }
                        let base = path.and_then(Path::parent).ok_or("This glTF has external buffers. Preview a self-contained GLB or the extracted model.")?;
                        let base_canon = std::fs::canonicalize(base)
                            .map_err(|e| format!("Could not resolve glTF model folder: {e}"))?;
                        let target_canon = std::fs::canonicalize(base.join(rel))
                            .map_err(|e| format!("Could not resolve glTF buffer: {e}"))?;
                        if !target_canon.starts_with(&base_canon) {
                            return Err(
                                "glTF external buffer escapes the model folder. Use a self-contained GLB."
                                    .into(),
                            );
                        }
                        super::artifacts::read_file(&target_canon)?
                    }
                };
                buffers.push(data);
            }
            fn node(
                n: gltf::Node<'_>,
                parent: Mat4,
                buffers: &[Vec<u8>],
                out: &mut Mesh,
                depth: usize,
                visits: &mut usize,
            ) -> Result<(), String> {
                if depth > MAX_GLTF_NODE_DEPTH {
                    return Err("The glTF scene hierarchy is too deep to preview.".into());
                }
                *visits = visits.saturating_add(1);
                if *visits > MAX_GLTF_NODE_VISITS {
                    return Err("The glTF scene contains too many nodes to preview.".into());
                }
                let transform = parent * Mat4::from_cols_array_2d(&n.transform().matrix());
                if let Some(m) = n.mesh() {
                    for primitive in m.primitives() {
                        let reader =
                            primitive.reader(|b| buffers.get(b.index()).map(Vec::as_slice));
                        let positions: Vec<_> = reader
                            .read_positions()
                            .ok_or("Missing glTF positions")?
                            .map(|p| transform.transform_point3(Vec3::from_array(p)))
                            .collect();
                        let indices: Vec<u32> = reader
                            .read_indices()
                            .map(|i| i.into_u32().collect())
                            .unwrap_or_else(|| (0..positions.len() as u32).collect());
                        let c = primitive
                            .material()
                            .pbr_metallic_roughness()
                            .base_color_factor();
                        let mut add = |ids: [u32; 3]| -> Result<(), String> {
                            if out.triangles >= MAX_TRIANGLES {
                                return Err(
                                    "This glTF model exceeds the 2,000,000-triangle preview limit."
                                        .into(),
                                );
                            }
                            let mut p = [Vec3::ZERO; 3];
                            for (n, i) in ids.iter().enumerate() {
                                p[n] = *positions
                                    .get(*i as usize)
                                    .ok_or("Invalid glTF vertex index")?;
                            }
                            out.triangle(p, [c[0], c[1], c[2]])
                        };
                        match primitive.mode() {
                            gltf::mesh::Mode::Triangles => {
                                for f in indices.chunks_exact(3) {
                                    add([f[0], f[1], f[2]])?;
                                }
                            }
                            gltf::mesh::Mode::TriangleStrip => {
                                for i in 2..indices.len() {
                                    if i % 2 == 0 {
                                        add([indices[i - 2], indices[i - 1], indices[i]])?;
                                    } else {
                                        add([indices[i - 1], indices[i - 2], indices[i]])?;
                                    }
                                }
                            }
                            gltf::mesh::Mode::TriangleFan => {
                                for i in 2..indices.len() {
                                    add([indices[0], indices[i - 1], indices[i]])?;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                for child in n.children() {
                    node(child, transform, buffers, out, depth + 1, visits)?;
                }
                Ok(())
            }
            // glTF is Y-up; the CAD viewport uses Z-up.
            let orientation = Mat4::from_rotation_x(std::f32::consts::FRAC_PI_2);
            let scene = gltf
                .default_scene()
                .or_else(|| gltf.scenes().next())
                .ok_or("No glTF scene")?;
            let mut visits = 0_usize;
            for n in scene.nodes() {
                node(n, orientation, &buffers, &mut mesh, 0, &mut visits)?;
            }
        }
        _ => return Err("Unsupported mesh format".into()),
    }
    mesh.normalize()?;
    i32::try_from(
        mesh.triangles
            .checked_mul(3)
            .ok_or("Mesh vertex count overflow")?,
    )
    .map_err(|_| {
        "This geometry exceeds the vertex count addressable by the graphics draw command."
    })?;
    Ok(Arc::new(mesh))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    Shaded,
    Edges,
    Wire,
}

fn format_dim(value: f32) -> String {
    if !value.is_finite() {
        return "—".into();
    }
    let abs = value.abs();
    if abs < 1e-6_f32 {
        return "0".into();
    }
    let raw = if abs >= 1000.0_f32 {
        format!("{value:.1}")
    } else if abs >= 10.0_f32 {
        format!("{value:.2}")
    } else if abs >= 0.1_f32 {
        format!("{value:.3}")
    } else {
        format!("{value:.4}")
    };
    if raw.contains('.') {
        raw.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        raw
    }
}

fn format_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn mesh_hud_btn(
    ui: &mut egui::Ui,
    label: &str,
    color: egui::Color32,
    active: bool,
    active_bg: egui::Color32,
    mono: bool,
    truncate: bool,
) -> egui::Response {
    let rt = if mono {
        if active {
            design::mono_bold(label, 11.0_f32).color(color)
        } else {
            egui::RichText::new(label)
                .monospace()
                .size(11.0_f32)
                .color(color)
        }
    } else if active {
        design::semibold(label, 11.5_f32).color(color)
    } else {
        design::medium(label, 11.5_f32).color(color)
    };
    ui.add(
        egui::Button::new(rt)
            .fill(if active {
                active_bg
            } else {
                egui::Color32::TRANSPARENT
            })
            .stroke(egui::Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(5))
            .wrap_mode(if truncate {
                egui::TextWrapMode::Truncate
            } else {
                egui::TextWrapMode::Extend
            })
            .min_size(egui::vec2(18.0_f32, 20.0_f32)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn mesh_hud_divider(ui: &mut egui::Ui, hairline: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(5.0_f32, 16.0_f32), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let x = rect.center().x;
        ui.painter().line_segment(
            [
                egui::pos2(x, rect.top() + 3.0_f32),
                egui::pos2(x, rect.bottom() - 3.0_f32),
            ],
            egui::Stroke::new(1.0_f32, hairline),
        );
    }
}

struct CachedMeshStats {
    mesh: Weak<Mesh>,
    stats_label: String,
    copy_text: String,
}

enum LazyGpu {
    Uninit,
    Ready(Gpu),
    Failed(String),
    Destroyed,
}

static RETIRED_GPUS: Mutex<Vec<Gpu>> = Mutex::new(Vec::new());

fn reap_retired_gpus(gl: &Arc<glow::Context>, take_one: bool) -> Option<Gpu> {
    let mut retired = RETIRED_GPUS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if retired.is_empty() {
        return None;
    }
    let current_thread = std::thread::current().id();
    let mut reused: Option<Gpu> = None;
    let mut remaining = Vec::new();
    for mut g in retired.drain(..) {
        if Arc::strong_count(&g.gl) <= 1 {
            // The owning GL context is already torn down; drop without GL calls.
            continue;
        }
        if g.gl_thread == current_thread && Arc::ptr_eq(&g.gl, gl) {
            if take_one && reused.is_none() {
                reused = Some(g);
            } else {
                unsafe {
                    g.destroy();
                }
            }
        } else {
            remaining.push(g);
        }
    }
    *retired = remaining;
    reused
}

pub struct Viewport {
    gpu: Arc<Mutex<LazyGpu>>,
    pub error: Option<String>,
    yaw: f32,
    pitch: f32,
    distance: f32,
    target: Vec3,
    mode: RenderMode,
    ortho: bool,
    grid: bool,
    stage_dark: Option<bool>,
    prev_ctrl_rect: Option<egui::Rect>,
    prev_stats_rect: Option<egui::Rect>,
    copied_until: f64,
    cached_stats: Option<CachedMeshStats>,
}
impl Drop for Viewport {
    fn drop(&mut self) {
        self.destroy();
    }
}
impl Viewport {
    fn with_gpu(gpu: LazyGpu, error: Option<String>) -> Self {
        Self {
            gpu: Arc::new(Mutex::new(gpu)),
            error,
            yaw: -0.8_f32,
            pitch: 0.55_f32,
            distance: 4.8_f32,
            target: Vec3::ZERO,
            mode: RenderMode::Shaded,
            ortho: false,
            grid: true,
            stage_dark: None,
            prev_ctrl_rect: None,
            prev_stats_rect: None,
            copied_until: 0.0,
            cached_stats: None,
        }
    }
    pub fn new(gl: Option<&Arc<glow::Context>>) -> Self {
        let (gpu, error) = match gl {
            Some(gl) => match unsafe { Gpu::new(gl.clone()) } {
                Ok(g) => (LazyGpu::Ready(g), None),
                Err(e) => (LazyGpu::Destroyed, Some(e)),
            },
            None => (
                LazyGpu::Destroyed,
                Some("OpenGL is unavailable for model previews.".into()),
            ),
        };
        Self::with_gpu(gpu, error)
    }
    pub(crate) fn new_lazy() -> Self {
        Self::with_gpu(LazyGpu::Uninit, None)
    }
    pub fn reset(&mut self) {
        self.yaw = -0.8_f32;
        self.pitch = 0.55_f32;
        self.distance = 4.8_f32;
        self.target = Vec3::ZERO;
    }
    pub fn destroy(&mut self) {
        let mut guard = self
            .gpu
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let prev = std::mem::replace(&mut *guard, LazyGpu::Destroyed);
        drop(guard);
        if let LazyGpu::Ready(mut g) = prev {
            g.mesh = None;
            if Arc::strong_count(&g.gl) > 1 {
                if std::thread::current().id() == g.gl_thread {
                    unsafe {
                        g.destroy();
                    }
                } else {
                    let mut retired = RETIRED_GPUS
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    retired.push(g);
                }
            }
        }
    }
    pub fn ui(&mut self, ui: &mut egui::Ui, mesh: &Arc<Mesh>) {
        if self.error.is_none() {
            if let Ok(guard) = self.gpu.lock() {
                if let LazyGpu::Failed(err) = &*guard {
                    self.error = Some(err.clone());
                }
            }
        }
        if let Some(e) = &self.error {
            design::state_card(
                ui,
                design::StateKind::Error,
                "3D preview unavailable",
                e,
                |_| {},
            );
            return;
        }

        let app_dark = ui.visuals().dark_mode;
        let dark_stage = self.stage_dark.unwrap_or(app_dark);
        let stage_p = theme::Palette::new(dark_stage);

        let stats_fresh = self.cached_stats.as_ref().is_some_and(|cached| {
            cached.mesh.strong_count() > 0 && std::ptr::eq(cached.mesh.as_ptr(), Arc::as_ptr(mesh))
        });
        if !stats_fresh {
            let dim_x = format_dim(mesh.extent[0]);
            let dim_y = format_dim(mesh.extent[1]);
            let dim_z = format_dim(mesh.extent[2]);
            let tri_count = format_count(mesh.triangles);
            let stats_label = format!("{dim_x}×{dim_y}×{dim_z} {} · {tri_count} tri", mesh.units);
            let copy_text = mesh.copy_summary();
            self.cached_stats = Some(CachedMeshStats {
                mesh: Arc::downgrade(mesh),
                stats_label,
                copy_text,
            });
            self.prev_stats_rect = None;
        }
        let stats_tip = if mesh.units == "m" {
            "Click to copy dimensions · Scene bounds in Studio’s Z-up view (X × Y × Z)\nDrag: orbit · Shift/Right-drag: pan · Scroll: zoom · Double-click: fit"
        } else {
            "Click to copy dimensions · Bounding envelope X × Y × Z in file units\nDrag: orbit · Shift/Right-drag: pan · Scroll: zoom · Double-click: fit"
        };

        // Edge-to-edge 3D OpenGL viewport (0px top chrome).
        let (rect, response) = ui.allocate_exact_size(
            ui.available_size().max(egui::vec2(80.0_f32, 120.0_f32)),
            egui::Sense::click_and_drag(),
        );
        let stage_bg = if dark_stage {
            egui::Color32::from_rgb(28, 30, 34)
        } else {
            egui::Color32::from_rgb(236, 233, 226)
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, stage_bg);

        let safe = super::renderers::shell::hud_safe_zones(ui.ctx());
        let inset = 10.0_f32;
        let gap = 8.0_f32;
        let hud_h = 26.0_f32;
        let triad_radius = 38.0_f32;
        let triad_center =
            rect.right_top() + egui::vec2(-48.0_f32, 48.0_f32 + safe.top_right_inset);
        let bottom_hud_clearance =
            if safe.bottom_right_height > 0.0_f32 && rect.width() < 460.0_f32 {
                safe.bottom_right_height + hud_h + 12.0_f32
            } else {
                safe.bottom_right_height.max(hud_h + 6.0_f32)
            };
        let triad_bottom_limit = rect.bottom() - inset - bottom_hud_clearance;
        let triad_visible = rect.width() >= 140.0_f32
            && triad_center.y + triad_radius + 6.0_f32 <= triad_bottom_limit;

        // Exclude floating HUD capsules AND the clickable orientation triad from orbit/pan/zoom/reset.
        let (pointer_pos, press_origin, delta, shift_down, scroll_y, now) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.press_origin(),
                i.pointer.delta(),
                i.modifiers.shift,
                i.smooth_scroll_delta.y,
                i.time,
            )
        });
        let interact_pos = response.interact_pointer_pos();
        let popup_open = egui::Popup::is_any_open(ui.ctx());
        let in_hud = |pos: egui::Pos2| {
            self.prev_ctrl_rect.is_some_and(|r| r.contains(pos))
                || self.prev_stats_rect.is_some_and(|r| r.contains(pos))
                || (triad_visible && triad_center.distance(pos) <= triad_radius + 4.0_f32)
        };
        let pointer_over_hud = popup_open || pointer_pos.is_some_and(in_hud);
        let press_in_hud = popup_open
            || press_origin.is_some_and(in_hud)
            || interact_pos.is_some_and(in_hud);

        let pan = !press_in_hud
            && (response.dragged_by(egui::PointerButton::Secondary)
                || (response.dragged() && shift_down));
        let compute_basis = |yaw: f32, pitch: f32| -> (Vec3, Vec3, Vec3) {
            let eye_dir = Vec3::new(
                yaw.cos() * pitch.cos(),
                yaw.sin() * pitch.cos(),
                pitch.sin(),
            );
            let raw_right = Vec3::Z.cross(eye_dir);
            let right = if raw_right.length_squared() > 1e-6_f32 {
                raw_right.normalize()
            } else {
                Vec3::new(-yaw.sin(), yaw.cos(), 0.0_f32).normalize_or_zero()
            };
            let up = eye_dir.cross(right).normalize();
            (eye_dir, right, up)
        };
        let (_, right_pre, up_pre) = compute_basis(self.yaw, self.pitch);
        if pan {
            self.target += (-right_pre * delta.x + up_pre * delta.y) * self.distance * 0.0015_f32;
        } else if response.dragged() && !press_in_hud {
            self.yaw -= delta.x * 0.009_f32;
            self.pitch = (self.pitch + delta.y * 0.009_f32).clamp(-1.565_f32, 1.565_f32);
        }
        if response.hovered() && !pointer_over_hud && scroll_y != 0.0_f32 {
            self.distance = (self.distance * (-scroll_y * 0.003_f32).exp()).clamp(0.3_f32, 100.0_f32);
        }
        if response.double_clicked() && !press_in_hud && !pointer_over_hud {
            self.reset();
        }
        let (eye_dir, right, up) = compute_basis(self.yaw, self.pitch);
        let eye = self.target + eye_dir * self.distance;
        let aspect = (rect.width() / rect.height().max(1.0_f32)).max(0.01_f32);
        let proj = if self.ortho {
            let half_h = self.distance * (22.5_f32.to_radians()).tan();
            let half_w = half_h * aspect;
            Mat4::orthographic_rh_gl(-half_w, half_w, -half_h, half_h, -100.0_f32, 300.0_f32)
        } else {
            Mat4::perspective_rh_gl(45.0_f32.to_radians(), aspect, 0.01_f32, 300.0_f32)
        };
        let vp = proj * Mat4::look_at_rh(eye, self.target, up);

        let can_paint = self
            .gpu
            .lock()
            .is_ok_and(|g| matches!(&*g, LazyGpu::Uninit | LazyGpu::Ready(_)));
        if can_paint {
            let gpu = Arc::clone(&self.gpu);
            let mesh = Arc::clone(mesh);
            let ctx = ui.ctx().clone();
            let mode = self.mode;
            let grid = self.grid;
            ui.painter().add(egui::PaintCallback {
                rect,
                callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |_, painter| {
                    if let Ok(mut slot) = gpu.lock() {
                        match &mut *slot {
                            LazyGpu::Uninit => {
                                let gl = painter.gl();
                                let initialized = match reap_retired_gpus(gl, true) {
                                    Some(reused) => Ok(reused),
                                    None => unsafe { Gpu::new(Arc::clone(gl)) },
                                };
                                match initialized {
                                    Ok(g) => *slot = LazyGpu::Ready(g),
                                    Err(err) => {
                                        *slot = LazyGpu::Failed(err);
                                        ctx.request_repaint();
                                        return;
                                    }
                                }
                            }
                            LazyGpu::Ready(_) => {
                                let _ = reap_retired_gpus(painter.gl(), false);
                            }
                            LazyGpu::Failed(_) | LazyGpu::Destroyed => return,
                        }
                        if let LazyGpu::Ready(gpu) = &mut *slot {
                            unsafe {
                                gpu.paint(&mesh, &vp, eye, mode, grid, dark_stage);
                            }
                        }
                    }
                })),
            });
        }

        let painter = ui.painter().with_clip_rect(rect);

        // Crisp top-right interactive orientation triad (`>= 5.75px` worst-case Z clearance)
        // with click-to-snap on X / Y / Z (clicking an already-snapped axis flips ±axis).
        let mut triad_snap: Option<&'static str> = None;
        if triad_visible {
            let center = triad_center;
            let triad_bg = if dark_stage {
                egui::Color32::from_rgba_unmultiplied(22, 24, 28, 228)
            } else {
                egui::Color32::from_rgba_unmultiplied(250, 248, 242, 236)
            };
            let triad_surface = stage_bg.blend(triad_bg);
            painter.circle_filled(center, triad_radius, triad_bg);
            painter.circle_stroke(
                center,
                triad_radius,
                egui::Stroke::new(0.75_f32, stage_p.border),
            );
            let mut axes = if dark_stage {
                [
                    (
                        Vec3::X,
                        "X",
                        "Snap to +X right view (click again for −X left)",
                        stage_p.ink_on(egui::Color32::from_rgb(232, 118, 112), triad_surface),
                    ),
                    (
                        Vec3::Y,
                        "Y",
                        "Snap to +Y back view (click again for −Y front)",
                        stage_p.ink_on(egui::Color32::from_rgb(134, 202, 112), triad_surface),
                    ),
                    (
                        Vec3::Z,
                        "Z",
                        "Snap to +Z top view (click again for −Z bottom)",
                        stage_p.ink_on(egui::Color32::from_rgb(114, 168, 236), triad_surface),
                    ),
                ]
            } else {
                [
                    (
                        Vec3::X,
                        "X",
                        "Snap to +X right view (click again for −X left)",
                        stage_p.ink_on(egui::Color32::from_rgb(186, 56, 50), triad_surface),
                    ),
                    (
                        Vec3::Y,
                        "Y",
                        "Snap to +Y back view (click again for −Y front)",
                        stage_p.ink_on(egui::Color32::from_rgb(46, 126, 46), triad_surface),
                    ),
                    (
                        Vec3::Z,
                        "Z",
                        "Snap to +Z top view (click again for −Z bottom)",
                        stage_p.ink_on(egui::Color32::from_rgb(44, 102, 184), triad_surface),
                    ),
                ]
            };
            // Back-to-front paint order
            axes.sort_by(|a, b| a.0.dot(eye_dir).total_cmp(&b.0.dot(eye_dir)));

            const ARM_LEN: f32 = 18.0_f32;
            const LABEL_OFF: f32 = 8.0_f32;
            let axis_geom: [(Vec3, &'static str, &'static str, egui::Color32, egui::Pos2, egui::Pos2); 3] =
                axes.map(|(axis, label, tip_text, color)| {
                    let proj_2d = egui::vec2(axis.dot(right), -axis.dot(up));
                    let tip = center + proj_2d * ARM_LEN;
                    let len = proj_2d.length();
                    let label_pos = if len > 0.12_f32 {
                        tip + (proj_2d / len) * LABEL_OFF
                    } else {
                        tip + egui::vec2(0.0_f32, -LABEL_OFF)
                    };
                    (axis, label, tip_text, color, tip, label_pos)
                });

            // Hit-test back-to-front so egui's last-registered-on-top Z-order gives
            // the front-most axis priority on overlapping foreshortened hit rects.
            let mut hovered_axis: Option<&'static str> = None;
            for &(_, label, tip_text, _, _, label_pos) in &axis_geom {
                let hit_rect = egui::Rect::from_center_size(label_pos, egui::Vec2::splat(18.0_f32));
                let hit = ui
                    .interact(hit_rect, ui.id().with(("mesh-triad-axis", label)), egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(tip_text);
                if hit.hovered() {
                    hovered_axis = Some(label);
                }
                if hit.clicked() {
                    triad_snap = Some(label);
                }
            }

            let axis_font = egui::FontId::new(10.0_f32, theme::font_mono_bold());
            for &(_, label, _, color, tip, label_pos) in &axis_geom {
                let is_hov = hovered_axis == Some(label);
                painter.line_segment(
                    [center, tip],
                    egui::Stroke::new(if is_hov { 2.25_f32 } else { 1.75_f32 }, color),
                );
                painter.circle_filled(tip, if is_hov { 2.5_f32 } else { 2.0_f32 }, color);
                if is_hov {
                    painter.circle_filled(label_pos, 8.5_f32, color.gamma_multiply(0.24_f32));
                }
                painter.text(
                    label_pos,
                    egui::Align2::CENTER_CENTER,
                    label,
                    axis_font.clone(),
                    color,
                );
            }
            painter.circle_filled(
                center,
                2.2_f32,
                stage_p.ink_on(stage_p.muted, triad_surface),
            );
        }
        if let Some(axis_lbl) = triad_snap {
            match axis_lbl {
                "X" => {
                    let at_pos_x = self.yaw.abs() < 0.04_f32 && self.pitch.abs() < 0.04_f32;
                    self.yaw = if at_pos_x { std::f32::consts::PI } else { 0.0_f32 };
                    self.pitch = 0.0_f32;
                }
                "Y" => {
                    let at_pos_y = (self.yaw - std::f32::consts::FRAC_PI_2).abs() < 0.04_f32
                        && self.pitch.abs() < 0.04_f32;
                    self.yaw = if at_pos_y {
                        -std::f32::consts::FRAC_PI_2
                    } else {
                        std::f32::consts::FRAC_PI_2
                    };
                    self.pitch = 0.0_f32;
                }
                "Z" => {
                    let at_top = (self.pitch - 1.565_f32).abs() < 0.04_f32;
                    self.yaw = -std::f32::consts::FRAC_PI_2;
                    self.pitch = if at_top { -1.565_f32 } else { 1.565_f32 };
                }
                _ => {}
            }
            self.target = Vec3::ZERO;
            ui.ctx().request_repaint();
        }

        // Floating translucent glass HUD overlays inside the 3D viewport rect.
        if rect.width() >= 140.0_f32 && rect.height() >= 76.0_f32 {
            let show_copied = now < self.copied_until;
            if show_copied {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(120));
            }

            let g = super::renderers::canvas_kit::floating_glass_hud_palette(dark_stage, stage_p);
            let hud_surface = stage_bg.blend(g.bg);
            let hud_active_surface = hud_surface.blend(g.active_bg);
            let hud_divider = stage_p.hairline;
            let hud_text = stage_p.ink_on(g.text, hud_surface);
            let hud_muted = stage_p.ink_on(g.muted, hud_surface);
            let hud_accent = stage_p.ink_on(g.accent, hud_active_surface);
            let hud_active_bg = g.active_bg;

            let max_avail_w = (rect.width() - inset * 2.0_f32).max(80.0_f32);
            let right_reserve = if safe.bottom_right_width > 0.0_f32 {
                safe.bottom_right_width + gap
            } else {
                0.0_f32
            };
            let compact_views = rect.width() < 460.0_f32;
            let prev_ctrl_w = self.prev_ctrl_rect.map(|r| r.width());
            let prev_stats_w = self.prev_stats_rect.map(|r| r.width());
            let default_ctrl_w = if compact_views { 286.0_f32 } else { 416.0_f32 };
            let ctrl_w = prev_ctrl_w.unwrap_or(default_ctrl_w).min(max_avail_w);

            // 4-zone HUD contract:
            // - Top-Left: clickable stats pill (`X×Y×Z · N tri`) — stays clear of top-right Find overlay & triad.
            // - Top-Right: 3D orientation triad (offset cleanly below Find overlay if open).
            // - Bottom-Center: camera / projection / shading / grid / stage capsule, clamped left of ViewerShell info pill
            //   or lifted cleanly onto row 2 on narrow viewports so it never overlaps the bottom-right info pill.
            // - Bottom-Right: reserved exclusively for ViewerShell's info micro-pill.
            let ctrl_right_limit =
                (rect.right() - inset - right_reserve).max(rect.left() + inset + 40.0_f32);
            let fits_bottom_row =
                rect.left() + inset + ctrl_w <= rect.right() - inset - right_reserve + 1.0_f32;
            let ideal_ctrl_left = rect.center().x - ctrl_w * 0.5_f32;
            let (ctrl_left, bottom_y, ctrl_max_right) =
                if fits_bottom_row || safe.bottom_right_height <= 0.0_f32 {
                    let l = if ideal_ctrl_left + ctrl_w <= ctrl_right_limit {
                        ideal_ctrl_left.max(rect.left() + inset)
                    } else {
                        (ctrl_right_limit - ctrl_w).max(rect.left() + inset)
                    };
                    (l, rect.bottom() - inset, ctrl_right_limit.max(l + 40.0_f32))
                } else {
                    let full_right = rect.right() - inset;
                    let l = ideal_ctrl_left.clamp(
                        rect.left() + inset,
                        (full_right - ctrl_w).max(rect.left() + inset),
                    );
                    let lifted_y = (rect.bottom() - inset - safe.bottom_right_height - 6.0_f32)
                        .max(rect.top() + inset + hud_h);
                    (l, lifted_y, full_right.max(l + 40.0_f32))
                };
            let ctrl_max = egui::Rect::from_min_max(
                egui::pos2(ctrl_left, bottom_y - hud_h),
                egui::pos2(ctrl_max_right, bottom_y),
            );
            const FIND_OVERLAY_RESERVE_W: f32 = 314.0_f32;
            let triad_reserve_w = 96.0_f32;
            let (stats_top, max_stats_w) = if safe.top_right_inset > 0.0_f32 {
                let left_of_find = rect.width() - inset * 2.0_f32 - FIND_OVERLAY_RESERVE_W;
                if left_of_find >= 160.0_f32 {
                    (rect.top() + inset, left_of_find)
                } else {
                    (
                        rect.top() + inset + safe.top_right_inset,
                        (rect.width() - inset * 2.0_f32 - triad_reserve_w).max(80.0_f32),
                    )
                }
            } else {
                (
                    rect.top() + inset,
                    (rect.width() - inset * 2.0_f32 - triad_reserve_w).max(80.0_f32),
                )
            };
            let stats_left = rect.left() + inset;
            let stats_max = egui::Rect::from_min_max(
                egui::pos2(stats_left, stats_top),
                egui::pos2(
                    (stats_left + max_stats_w).min(rect.right() - inset),
                    stats_top + hud_h,
                ),
            );

            let mut hud_changed = false;

            // 1. Bottom-center translucent floating glass control capsule:
            // [ Iso | Top | Front | Right | Fit ] · [ Persp/Ortho ] · [ Shaded/Edges/Wire ] · [ Grid ] · [ Dark/Paper ]
            let ctrl_resp = ui.scope_builder(
                egui::UiBuilder::new()
                    .id_salt("mesh-viewport-ctrl-hud")
                    .max_rect(ctrl_max)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                    super::renderers::canvas_kit::apply_glass_hud_widget_visuals(ui, &g);
                    super::renderers::canvas_kit::floating_glass_hud_frame(dark_stage, stage_p)
                        .inner_margin(egui::Margin::symmetric(7, 3))
                        .show(ui, |ui| {
                            ui.set_height(20.0_f32);
                            let tight = rect.width() < 410.0_f32;
                            ui.spacing_mut().item_spacing =
                                egui::vec2(if tight { 1.0_f32 } else { 2.0_f32 }, 0.0_f32);
                            ui.spacing_mut().button_padding =
                                egui::vec2(if tight { 3.5_f32 } else { 5.0_f32 }, 1.0_f32);
                            ui.spacing_mut().interact_size = egui::vec2(18.0_f32, 20.0_f32);

                            let is_iso = (self.yaw + 0.8_f32).abs() < 0.04_f32
                                && (self.pitch - 0.55_f32).abs() < 0.04_f32;
                            let is_top = (self.pitch - 1.565_f32).abs() < 0.04_f32;
                            let is_front = (self.yaw + std::f32::consts::FRAC_PI_2).abs() < 0.04_f32
                                && self.pitch.abs() < 0.04_f32;
                            let is_right = self.yaw.abs() < 0.04_f32 && self.pitch.abs() < 0.04_f32;

                            if compact_views {
                                let (view_label, view_active) = if is_top {
                                    ("Top ▾", true)
                                } else if is_front {
                                    ("Front ▾", true)
                                } else if is_right {
                                    ("Right ▾", true)
                                } else {
                                    ("Iso ▾", is_iso)
                                };
                                if mesh_hud_btn(
                                    ui,
                                    view_label,
                                    if view_active { hud_accent } else { hud_text },
                                    view_active,
                                    hud_active_bg,
                                    false,
                                    false,
                                )
                                .on_hover_text("Cycle camera preset: Iso → Top → Front → Right")
                                .clicked()
                                {
                                    if is_iso {
                                        self.yaw = -std::f32::consts::FRAC_PI_2;
                                        self.pitch = 1.565_f32;
                                    } else if is_top {
                                        self.yaw = -std::f32::consts::FRAC_PI_2;
                                        self.pitch = 0.0_f32;
                                    } else if is_front {
                                        self.yaw = 0.0_f32;
                                        self.pitch = 0.0_f32;
                                    } else {
                                        self.yaw = -0.8_f32;
                                        self.pitch = 0.55_f32;
                                    }
                                    self.target = Vec3::ZERO;
                                    hud_changed = true;
                                }
                            } else {
                                if mesh_hud_btn(
                                    ui,
                                    "Iso",
                                    if is_iso { hud_accent } else { hud_text },
                                    is_iso,
                                    hud_active_bg,
                                    false,
                                    false,
                                )
                                .on_hover_text("Isometric camera preset")
                                .clicked()
                                {
                                    self.yaw = -0.8_f32;
                                    self.pitch = 0.55_f32;
                                    self.target = Vec3::ZERO;
                                    hud_changed = true;
                                }
                                if mesh_hud_btn(
                                    ui,
                                    "Top",
                                    if is_top { hud_accent } else { hud_text },
                                    is_top,
                                    hud_active_bg,
                                    false,
                                    false,
                                )
                                .on_hover_text("Top camera preset")
                                .clicked()
                                {
                                    self.yaw = -std::f32::consts::FRAC_PI_2;
                                    self.pitch = 1.565_f32;
                                    self.target = Vec3::ZERO;
                                    hud_changed = true;
                                }
                                if mesh_hud_btn(
                                    ui,
                                    "Front",
                                    if is_front { hud_accent } else { hud_text },
                                    is_front,
                                    hud_active_bg,
                                    false,
                                    false,
                                )
                                .on_hover_text("Front camera preset")
                                .clicked()
                                {
                                    self.yaw = -std::f32::consts::FRAC_PI_2;
                                    self.pitch = 0.0_f32;
                                    self.target = Vec3::ZERO;
                                    hud_changed = true;
                                }
                                if mesh_hud_btn(
                                    ui,
                                    "Right",
                                    if is_right { hud_accent } else { hud_text },
                                    is_right,
                                    hud_active_bg,
                                    false,
                                    false,
                                )
                                .on_hover_text("Right side camera preset")
                                .clicked()
                                {
                                    self.yaw = 0.0_f32;
                                    self.pitch = 0.0_f32;
                                    self.target = Vec3::ZERO;
                                    hud_changed = true;
                                }
                            }
                            if mesh_hud_btn(ui, "Fit", hud_text, false, hud_active_bg, false, false)
                                .on_hover_text("Reset camera and fit model to viewport (double-click)")
                                .clicked()
                            {
                                self.reset();
                                hud_changed = true;
                            }

                            mesh_hud_divider(ui, hud_divider);

                            let proj_label = if self.ortho { "Ortho ▾" } else { "Persp ▾" };
                            if mesh_hud_btn(
                                ui,
                                proj_label,
                                if self.ortho { hud_accent } else { hud_text },
                                self.ortho,
                                hud_active_bg,
                                false,
                                false,
                            )
                            .on_hover_text("Toggle Perspective / Orthographic projection")
                            .clicked()
                            {
                                self.ortho = !self.ortho;
                                hud_changed = true;
                            }

                            mesh_hud_divider(ui, hud_divider);

                            let mode_label = match self.mode {
                                RenderMode::Shaded => "Shaded ▾",
                                RenderMode::Edges => "Edges ▾",
                                RenderMode::Wire => "Wire ▾",
                            };
                            let mode_alt = self.mode != RenderMode::Shaded;
                            if mesh_hud_btn(
                                ui,
                                mode_label,
                                if mode_alt { hud_accent } else { hud_text },
                                mode_alt,
                                hud_active_bg,
                                false,
                                false,
                            )
                            .on_hover_text("Cycle render mode: Shaded → Edges → Wire")
                            .clicked()
                            {
                                self.mode = match self.mode {
                                    RenderMode::Shaded => RenderMode::Edges,
                                    RenderMode::Edges => RenderMode::Wire,
                                    RenderMode::Wire => RenderMode::Shaded,
                                };
                                hud_changed = true;
                            }

                            mesh_hud_divider(ui, hud_divider);

                            if mesh_hud_btn(
                                ui,
                                "Grid",
                                if self.grid { hud_accent } else { hud_muted },
                                self.grid,
                                hud_active_bg,
                                false,
                                false,
                            )
                            .on_hover_text("Toggle ground reference grid seated at mesh base")
                            .clicked()
                            {
                                self.grid = !self.grid;
                                hud_changed = true;
                            }

                            mesh_hud_divider(ui, hud_divider);

                            let stage_label = if dark_stage { "Dark ▾" } else { "Paper ▾" };
                            if mesh_hud_btn(
                                ui,
                                stage_label,
                                hud_text,
                                false,
                                hud_active_bg,
                                false,
                                false,
                            )
                            .on_hover_text("Toggle 3D stage mat between Dark Studio and Light Paper")
                            .clicked()
                            {
                                self.stage_dark = Some(!dark_stage);
                                hud_changed = true;
                            }
                        })
                        .response
                        .rect
                },
            );
            let actual_ctrl = ctrl_resp.inner;
            let ctrl_shifted =
                prev_ctrl_w.is_none_or(|w| (w - actual_ctrl.width()).abs() > 0.5_f32);
            self.prev_ctrl_rect = Some(actual_ctrl);

            // 2. Top-left compact clickable stats pill (`X×Y×Z · N tri`) — stays clear of top-right chrome & bottom capsule.
            let show_stats =
                rect.width() >= 210.0_f32 && stats_top + hud_h + 6.0_f32 <= ctrl_max.top();
            let mut stats_shifted = false;
            if show_stats {
                let stats_label = if show_copied {
                    "Copied dimensions ✓"
                } else {
                    self.cached_stats
                        .as_ref()
                        .map_or("", |c| c.stats_label.as_str())
                };
                let copy_text = self
                    .cached_stats
                    .as_ref()
                    .map_or("", |c| c.copy_text.as_str());
                let copied_until = &mut self.copied_until;
                let stats_resp = ui.scope_builder(
                    egui::UiBuilder::new()
                        .id_salt("mesh-viewport-stats-hud")
                        .max_rect(stats_max)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.set_clip_rect(rect.intersect(ui.clip_rect()));
                        super::renderers::canvas_kit::apply_glass_hud_widget_visuals(ui, &g);
                        super::renderers::canvas_kit::floating_glass_hud_frame(dark_stage, stage_p)
                            .inner_margin(egui::Margin::symmetric(5, 3))
                            .show(ui, |ui| {
                                ui.set_height(20.0_f32);
                                ui.set_max_width((max_stats_w - 10.0_f32).max(60.0_f32));
                                ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);
                                ui.spacing_mut().interact_size = egui::vec2(18.0_f32, 20.0_f32);

                                if mesh_hud_btn(
                                    ui,
                                    stats_label,
                                    if show_copied { hud_accent } else { hud_muted },
                                    show_copied,
                                    hud_active_bg,
                                    true,
                                    true,
                                )
                                .on_hover_text(stats_tip)
                                .clicked()
                                {
                                    ui.ctx().copy_text(copy_text.to_owned());
                                    *copied_until = now + 1.2;
                                    hud_changed = true;
                                }
                            })
                            .response
                            .rect
                    },
                );
                let actual_stats = stats_resp.inner;
                stats_shifted =
                    prev_stats_w.is_none_or(|w| (w - actual_stats.width()).abs() > 0.5_f32);
                self.prev_stats_rect = Some(actual_stats);
            } else {
                self.prev_stats_rect = None;
            }

            if hud_changed || ctrl_shifted || stats_shifted {
                ui.ctx().request_repaint();
            }
        } else {
            self.prev_ctrl_rect = None;
            self.prev_stats_rect = None;
        }
    }
}

struct Gpu {
    gl: Arc<glow::Context>,
    gl_thread: ThreadId,
    program: glow::Program,
    u_matrix: Option<glow::UniformLocation>,
    u_eye_pos: Option<glow::UniformLocation>,
    u_mode: Option<glow::UniformLocation>,
    u_edge_color: Option<glow::UniformLocation>,
    vao: glow::VertexArray,
    buffer: glow::Buffer,
    edges: glow::Buffer,
    grid_buffer: glow::Buffer,
    mesh: Option<Arc<Mesh>>,
    edge_count: Option<i32>,
    edges_uploaded: bool,
    grid_count: i32,
    grid_state: Option<(u32, bool)>,
}
impl Gpu {
    unsafe fn new(gl: Arc<glow::Context>) -> Result<Self, String> {
        let version = if gl.version().is_embedded {
            "#version 300 es\nprecision mediump float;\n"
        } else {
            "#version 150\n"
        };
        let program = gl.create_program()?;
        let vert_src = r#"
in vec3 position;
in vec3 normal;
in vec3 color;
uniform mat4 matrix;
out vec3 v_pos;
out vec3 v_n;
out vec3 v_c;
void main() {
    gl_Position = matrix * vec4(position, 1.0);
    v_pos = position;
    v_n = normal;
    v_c = color;
}
"#;
        let frag_src = r#"
in vec3 v_pos;
in vec3 v_n;
in vec3 v_c;
uniform int mode;
uniform vec3 eye_pos;
uniform vec3 edge_color;
out vec4 frag;
void main() {
    if (mode == 0) {
        float r = length(v_pos.xy);
        float fade = 1.0 - smoothstep(1.35, 3.0, r);
        if (fade <= 0.002) {
            discard;
        }
        frag = vec4(v_c, fade * 0.88);
        return;
    }
    if (mode == 2) {
        frag = vec4(edge_color, 1.0);
        return;
    }
    float nlen = length(v_n);
    vec3 N = nlen > 0.00001 ? (v_n / nlen) : vec3(0.0, 0.0, 1.0);
    vec3 view_vec = eye_pos - v_pos;
    float vlen = length(view_vec);
    vec3 V = vlen > 0.00001 ? (view_vec / vlen) : vec3(0.0, 0.0, 1.0);
    vec3 Nf = dot(N, V) < 0.0 ? -N : N;

    vec3 L_key = normalize(vec3(0.55, -0.62, 0.78));
    float key = max(dot(Nf, L_key), 0.0);

    float hemi = 0.5 + 0.5 * Nf.z;
    vec3 fill_col = mix(vec3(0.24, 0.23, 0.22), vec3(0.38, 0.41, 0.47), hemi);

    vec3 L_rim = normalize(vec3(-0.68, 0.58, 0.44));
    float rim_dir = max(dot(Nf, L_rim), 0.0);
    float fresnel = pow(1.0 - clamp(dot(Nf, V), 0.0, 1.0), 2.5);
    vec3 rim_col = vec3(0.20, 0.24, 0.32) * (0.35 * rim_dir + 0.65 * fresnel);

    vec3 H = normalize(L_key + V);
    float spec = pow(max(dot(Nf, H), 0.0), 36.0) * 0.14;

    vec3 lit_col = v_c * (fill_col + vec3(0.76, 0.74, 0.71) * key) + rim_col + vec3(spec);
    frag = vec4(clamp(lit_col, 0.0, 1.0), 1.0);
}
"#;
        for (kind, source) in [
            (glow::VERTEX_SHADER, vert_src),
            (glow::FRAGMENT_SHADER, frag_src),
        ] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, &format!("{version}{source}"));
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let error = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                gl.delete_program(program);
                return Err(error);
            }
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        for (i, name) in ["position", "normal", "color"].iter().enumerate() {
            gl.bind_attrib_location(program, i as u32, name);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            let error = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(error);
        }
        let u_matrix = gl.get_uniform_location(program, "matrix");
        let u_eye_pos = gl.get_uniform_location(program, "eye_pos");
        let u_mode = gl.get_uniform_location(program, "mode");
        let u_edge_color = gl.get_uniform_location(program, "edge_color");
        let vao = gl.create_vertex_array()?;
        let buffer = gl.create_buffer()?;
        let edges = gl.create_buffer()?;
        let grid_buffer = gl.create_buffer()?;
        Ok(Self {
            gl,
            gl_thread: std::thread::current().id(),
            program,
            u_matrix,
            u_eye_pos,
            u_mode,
            u_edge_color,
            vao,
            buffer,
            edges,
            grid_buffer,
            mesh: None,
            edge_count: None,
            edges_uploaded: false,
            grid_count: 0,
            grid_state: None,
        })
    }
    unsafe fn upload_grid(&mut self, z: f32, dark_stage: bool) {
        let key = (z.to_bits(), dark_stage);
        if self.grid_state == Some(key) {
            return;
        }
        let (minor, major, x_axis, y_axis) = if dark_stage {
            (
                [0.19_f32, 0.21_f32, 0.24_f32],
                [0.29_f32, 0.31_f32, 0.35_f32],
                [0.58_f32, 0.30_f32, 0.29_f32],
                [0.31_f32, 0.50_f32, 0.33_f32],
            )
        } else {
            (
                [0.80_f32, 0.78_f32, 0.74_f32],
                [0.67_f32, 0.65_f32, 0.61_f32],
                [0.74_f32, 0.34_f32, 0.32_f32],
                [0.32_f32, 0.56_f32, 0.34_f32],
            )
        };
        let mut grid = Vec::with_capacity(25 * 36);
        let mut push_segment = |a: [f32; 3], b: [f32; 3], col: [f32; 3]| {
            for p in [a, b] {
                grid.extend_from_slice(&p);
                grid.extend_from_slice(&[0.0_f32, 0.0_f32, 1.0_f32]);
                grid.extend_from_slice(&col);
            }
        };
        for i in -12..=12 {
            let f = i as f32 * 0.25_f32;
            let col_y = if i == 0 {
                y_axis
            } else if i % 4 == 0 {
                major
            } else {
                minor
            };
            let col_x = if i == 0 {
                x_axis
            } else if i % 4 == 0 {
                major
            } else {
                minor
            };
            push_segment([f, -3.0_f32, z], [f, 3.0_f32, z], col_y);
            push_segment([-3.0_f32, f, z], [3.0_f32, f, z], col_x);
        }
        self.gl
            .bind_buffer(glow::ARRAY_BUFFER, Some(self.grid_buffer));
        self.gl.buffer_data_u8_slice(
            glow::ARRAY_BUFFER,
            float_bytes(&grid),
            glow::DYNAMIC_DRAW,
        );
        self.grid_count = (grid.len() / 9) as i32;
        self.grid_state = Some(key);
    }
    unsafe fn attributes(&self, buffer: glow::Buffer) {
        let gl = &self.gl;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
        for i in 0..3 {
            gl.enable_vertex_attrib_array(i);
            gl.vertex_attrib_pointer_f32(i, 3, glow::FLOAT, false, 36, (i * 12) as i32);
        }
    }
    unsafe fn paint(
        &mut self,
        mesh: &Arc<Mesh>,
        matrix: &Mat4,
        eye: Vec3,
        mode: RenderMode,
        grid: bool,
        dark_stage: bool,
    ) {
        let gl = &self.gl;
        gl.bind_vertex_array(Some(self.vao));
        if self.mesh.as_ref().is_none_or(|old| !Arc::ptr_eq(old, mesh)) {
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.buffer));
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                float_bytes(&mesh.vertices),
                glow::STATIC_DRAW,
            );
            self.edge_count = mesh
                .triangles
                .checked_mul(6)
                .and_then(|c| i32::try_from(c).ok());
            self.edges_uploaded = false;
            self.mesh = Some(mesh.clone());
        }
        if mode != RenderMode::Shaded && !self.edges_uploaded {
            if let Some(count) = self.edge_count {
                let mut edges = Vec::with_capacity(count as usize);
                for i in 0..mesh.triangles as u32 {
                    let base = i * 3;
                    edges.extend_from_slice(&[
                        base,
                        base + 1,
                        base + 1,
                        base + 2,
                        base + 2,
                        base,
                    ]);
                }
                self.gl
                    .bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.edges));
                self.gl.buffer_data_u8_slice(
                    glow::ELEMENT_ARRAY_BUFFER,
                    u32_bytes(&edges),
                    glow::STATIC_DRAW,
                );
            }
            self.edges_uploaded = true;
        }
        if grid {
            self.upload_grid(mesh.min_z - 0.004_f32, dark_stage);
        }
        let gl = &self.gl;
        gl.enable(glow::DEPTH_TEST);
        gl.depth_func(glow::LEQUAL);
        gl.depth_mask(true);
        gl.clear_depth_f32(1.0_f32);
        gl.clear(glow::DEPTH_BUFFER_BIT);
        gl.disable(glow::CULL_FACE);
        gl.disable(glow::BLEND);
        gl.use_program(Some(self.program));
        gl.uniform_matrix_4_f32_slice(
            self.u_matrix.as_ref(),
            false,
            &matrix.to_cols_array(),
        );
        gl.uniform_3_f32(self.u_eye_pos.as_ref(), eye.x, eye.y, eye.z);
        self.attributes(self.buffer);
        match mode {
            RenderMode::Shaded => {
                gl.uniform_1_i32(self.u_mode.as_ref(), 1);
                gl.draw_arrays(glow::TRIANGLES, 0, (mesh.triangles * 3) as i32);
            }
            RenderMode::Edges => {
                gl.enable(glow::POLYGON_OFFSET_FILL);
                gl.polygon_offset(1.0_f32, 1.0_f32);
                gl.uniform_1_i32(self.u_mode.as_ref(), 1);
                gl.draw_arrays(glow::TRIANGLES, 0, (mesh.triangles * 3) as i32);
                gl.disable(glow::POLYGON_OFFSET_FILL);
                if let Some(edge_count) = self.edge_count {
                    let ec = if dark_stage {
                        [0.14_f32, 0.16_f32, 0.19_f32]
                    } else {
                        [0.24_f32, 0.25_f32, 0.27_f32]
                    };
                    gl.uniform_3_f32(self.u_edge_color.as_ref(), ec[0], ec[1], ec[2]);
                    gl.uniform_1_i32(self.u_mode.as_ref(), 2);
                    gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.edges));
                    gl.draw_elements(glow::LINES, edge_count, glow::UNSIGNED_INT, 0);
                }
            }
            RenderMode::Wire => {
                if let Some(edge_count) = self.edge_count {
                    let wc = if dark_stage {
                        [0.72_f32, 0.78_f32, 0.86_f32]
                    } else {
                        [0.22_f32, 0.28_f32, 0.36_f32]
                    };
                    gl.uniform_3_f32(self.u_edge_color.as_ref(), wc[0], wc[1], wc[2]);
                    gl.uniform_1_i32(self.u_mode.as_ref(), 2);
                    gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(self.edges));
                    gl.draw_elements(glow::LINES, edge_count, glow::UNSIGNED_INT, 0);
                }
            }
        }
        if grid && self.grid_count > 0 {
            gl.depth_mask(false);
            gl.enable(glow::BLEND);
            gl.blend_func_separate(
                glow::SRC_ALPHA,
                glow::ONE_MINUS_SRC_ALPHA,
                glow::ZERO,
                glow::ONE,
            );
            gl.uniform_1_i32(self.u_mode.as_ref(), 0);
            self.attributes(self.grid_buffer);
            gl.draw_arrays(glow::LINES, 0, self.grid_count);
            gl.disable(glow::BLEND);
        }
        gl.disable(glow::DEPTH_TEST);
        gl.depth_mask(false);
        gl.bind_vertex_array(None);
    }
    unsafe fn destroy(&mut self) {
        self.gl.delete_buffer(self.buffer);
        self.gl.delete_buffer(self.edges);
        self.gl.delete_buffer(self.grid_buffer);
        self.gl.delete_vertex_array(self.vao);
        self.gl.delete_program(self.program);
    }
}
/// Zero-copy native-endian byte view of a contiguous `f32` slice for OpenGL buffer upload.
fn float_bytes(values: &[f32]) -> &[u8] {
    // SAFETY: `f32` has no padding bytes, `u8` has alignment 1, and `values` is valid
    // for `size_of_val(values)` contiguous initialized bytes for the returned lifetime.
    unsafe {
        std::slice::from_raw_parts(
            values.as_ptr().cast::<u8>(),
            std::mem::size_of_val(values),
        )
    }
}

/// Zero-copy native-endian byte view of a contiguous `u32` slice for OpenGL buffer upload.
fn u32_bytes(values: &[u32]) -> &[u8] {
    // SAFETY: `u32` has no padding bytes, `u8` has alignment 1, and `values` is valid
    // for `size_of_val(values)` contiguous initialized bytes for the returned lifetime.
    unsafe {
        std::slice::from_raw_parts(
            values.as_ptr().cast::<u8>(),
            std::mem::size_of_val(values),
        )
    }
}

// ---------------------------------------------------------------------------
// First-class `RendererRegistry` wrapper for 3D meshes (`builtin.mesh`)
// ---------------------------------------------------------------------------

pub(crate) fn mesh_renderer() -> Arc<dyn crate::desktop::renderers::FileRenderer> {
    renderer_adapter::mesh_renderer()
}

mod renderer_adapter {
    use super::{format_count, format_dim, load, Mesh, Viewport};
    use crate::desktop::{
        renderers::{
            FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
            RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
        },
        theme,
    };
    use eframe::egui::{self, Ui};
    use std::{borrow::Cow, sync::Arc};

    const MAX_MESH_BYTES: u64 = 128 * 1024 * 1024;

    pub(super) fn mesh_renderer() -> Arc<dyn FileRenderer> {
        Arc::new(MeshRenderer::new())
    }

    fn detect_mesh_ext(probe: &FileProbe) -> Option<&'static str> {
        for raw in [probe.format_id.as_str(), probe.ext.as_str()] {
            match raw.to_ascii_lowercase().as_str() {
                "stl" => return Some("stl"),
                "obj" => return Some("obj"),
                "glb" => return Some("glb"),
                "gltf" => return Some("gltf"),
                "3mf" => return Some("3mf"),
                _ => {}
            }
        }
        let mime = probe
            .declared_mime
            .split(';')
            .next()
            .map(str::trim)
            .unwrap_or("");
        if mime.eq_ignore_ascii_case("model/stl") || mime.eq_ignore_ascii_case("application/sla") {
            Some("stl")
        } else if mime.eq_ignore_ascii_case("model/obj") {
            Some("obj")
        } else if mime.eq_ignore_ascii_case("model/gltf-binary") {
            Some("glb")
        } else if mime.eq_ignore_ascii_case("model/gltf+json") {
            Some("gltf")
        } else if mime.eq_ignore_ascii_case("model/3mf")
            || mime.eq_ignore_ascii_case("application/vnd.ms-package.3dmanufacturing-3dmodel+xml")
        {
            Some("3mf")
        } else {
            None
        }
    }

    struct MeshRenderer {
        descriptor: RendererDescriptor,
    }

    impl MeshRenderer {
        fn new() -> Self {
            Self {
                descriptor: RendererDescriptor::builtin(
                    "builtin.mesh",
                    "3D Model",
                    RendererGroup::Visual,
                    92,
                    Some(MAX_MESH_BYTES),
                    true,
                    "Interactive 3D OpenGL mesh inspector for STL, OBJ, glTF/GLB, and 3MF with orbit/pan/zoom, projection, shading modes, and bounding envelope",
                ),
            }
        }
    }

    impl FileRenderer for MeshRenderer {
        fn descriptor(&self) -> &RendererDescriptor {
            &self.descriptor
        }

        fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
            detect_mesh_ext(probe).map(|_| 92)
        }

        fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
            let ext = detect_mesh_ext(&input.probe)
                .ok_or_else(|| "Unsupported 3D mesh format.".to_owned())?;
            let data: Cow<'_, [u8]> = if let Some(buf) = &input.bytes {
                if (buf.len() as u64) > MAX_MESH_BYTES {
                    return Err("3D model exceeds the 128 MiB preview limit.".into());
                }
                Cow::Borrowed(&**buf)
            } else {
                let (bytes, truncated) = input.read_bytes_capped(MAX_MESH_BYTES)?;
                if truncated {
                    return Err("3D model exceeds the 128 MiB preview limit.".into());
                }
                Cow::Owned(bytes)
            };
            let path = if input.allow_adjacent_resources {
                input.path.as_deref()
            } else {
                None
            };
            let mesh = load(data.as_ref(), ext, path)?;
            Ok(Box::new(MeshRenderedView {
                mesh,
                viewport: Viewport::new_lazy(),
                ext,
            }))
        }
    }

    struct MeshRenderedView {
        mesh: Arc<Mesh>,
        viewport: Viewport,
        ext: &'static str,
    }

    impl MeshRenderedView {
        fn copy_summary(&self) -> String {
            self.mesh.copy_summary()
        }
    }

    impl RenderedView for MeshRenderedView {
        fn renderer_id(&self) -> &str {
            "builtin.mesh"
        }

        fn label(&self) -> &str {
            "3D Model"
        }

        fn capabilities(&self) -> ViewCapabilities {
            ViewCapabilities {
                searchable: false,
                copyable: true,
                zoomable: true,
                wrappable: false,
            }
        }

        fn has_own_hud(&self) -> bool {
            true
        }

        fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
            match cmd {
                ViewCommand::ResetZoom => {
                    self.viewport.reset();
                }
                ViewCommand::Copy => {
                    ctx.copy_text(self.copy_summary());
                }
                ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
            }
        }

        fn metadata_chips(&self) -> Vec<MetadataChip> {
            let format_tag = match self.ext {
                "stl" => "STL",
                "obj" => "OBJ",
                "glb" => "GLB",
                "gltf" => "glTF",
                "3mf" => "3MF",
                _ => "3D",
            };
            vec![
                MetadataChip::tinted(format_tag, theme::BLUE),
                MetadataChip::plain(format!("{} tri", format_count(self.mesh.triangles))),
                MetadataChip::plain(format!(
                    "{}×{}×{} {}",
                    format_dim(self.mesh.extent[0]),
                    format_dim(self.mesh.extent[1]),
                    format_dim(self.mesh.extent[2]),
                    self.mesh.units,
                )),
            ]
        }

        fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
            self.viewport.ui(ui, &self.mesh);
        }
    }
}
